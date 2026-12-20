use super::bound_guild_fixture as ready;
use super::*;
use crate::db::tests::remote_stream::HranaFixture;
use crate::db::write_budget::MemberSqlWrites;
use crate::db_compat::{Connection, SqlExecutor};
use std::ops::Deref;
use std::time::Duration;

mod state_machine;

const SCHEMA_BATCH_LIMIT: u64 = 64 * 1024 * 1024;
const ENROLLMENT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ENROLLMENT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

trait ColVal: Sized + Send + 'static {
    fn from_row(r: &crate::db_compat::Row) -> Result<Self>;
}

macro_rules! impl_col_val {
    ($($t:ty),+ $(,)?) => {$(
        impl ColVal for $t {
            fn from_row(r: &crate::db_compat::Row) -> Result<Self> {
                Ok(r.get(0)?)
            }
        }
    )+};
}
impl_col_val!(i64, bool, String, Option<i64>);

#[derive(Clone)]
struct Bound {
    store: GuildDataStore,
    scope: GuildDataScope,
}

struct Dir {
    f: Fixture,
    bound: Bound,
}

impl Deref for Dir {
    type Target = Bound;
    fn deref(&self) -> &Self::Target {
        &self.bound
    }
}

impl Dir {
    async fn ready() -> Self {
        let (f, store, scope) = ready().await;
        Self {
            f,
            bound: Bound { store, scope },
        }
    }

    async fn init() -> Self {
        let dir = Self::ready().await;
        dir.init(1_000).await;
        dir
    }

    async fn completed() -> Self {
        let dir = Self::ready().await;
        complete_for_checks(&dir.store, &dir.scope).await;
        dir
    }

    async fn completed_backfilled() -> Self {
        let dir = Self::completed().await;
        dir.backfill().await;
        dir
    }

    async fn with_probe(probe: &std::sync::Arc<crate::db_compat::StartupProbe>) -> Self {
        let (f, store, scope) = ready_with_probe(probe).await;
        Self {
            f,
            bound: Bound { store, scope },
        }
    }

    async fn upgraded_from(from_ver: i64, seed_sql: &str) -> Self {
        let f = Fixture::new();
        let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
        let placement = f.placement(&reg, 10).await;
        let raw = Connection::open(&f.store_path).unwrap();
        apply_guild_fixture(&raw, 0, from_ver).unwrap();
        raw.execute_bounded(
            "INSERT INTO store_identity VALUES(1,?1,?2,NULL)",
            params![FAMILY, reg.id().as_str()],
            SCHEMA_BATCH_LIMIT,
        )
        .unwrap();
        raw.execute_bounded(
            "INSERT INTO guild_bindings VALUES(10,?1)",
            params![placement.revision()],
            SCHEMA_BATCH_LIMIT,
        )
        .unwrap();
        raw.execute_batch_bounded(
            &format!(
                "INSERT INTO guild_memberships VALUES(10,'{ENROLLMENT_A}',100,1,'{ENROLLMENT_B}');{seed_sql}"
            ),
            SCHEMA_BATCH_LIMIT,
        )
        .unwrap();
        apply_guild_fixture(&raw, from_ver, GUILD_BASELINE_VERSION).unwrap();
        drop(raw);
        let store = GuildDataStore::initialize(f.options(), reg).unwrap();
        let scope = GuildDataScope::new(
            placement,
            crate::db::GuildEnrollment {
                guild_id: 10,
                id: ENROLLMENT_A.into(),
                joined_at_ns: 100,
            },
        )
        .unwrap();
        Self {
            f,
            bound: Bound { store, scope },
        }
    }

    async fn add_guild(&self, guild_id: i64, enrollment_id: &str, joined_at_ns: i64) -> Bound {
        let placement = self.f.placement(&self.store.expected, guild_id).await;
        self.store
            .bind_initial_placement(placement.clone())
            .await
            .unwrap();
        let scope = GuildDataScope::new(
            placement,
            crate::db::GuildEnrollment {
                guild_id,
                id: enrollment_id.into(),
                joined_at_ns,
            },
        )
        .unwrap();
        self.store
            .bind_initial_membership(scope.clone())
            .await
            .unwrap();
        Bound {
            store: self.store.clone(),
            scope,
        }
    }

    fn reopen(&self) -> Bound {
        Bound {
            store: GuildDataStore::open(self.f.options(), self.store.expected.clone()).unwrap(),
            scope: self.scope.clone(),
        }
    }

    async fn remote_sqlite(&self) -> (HranaFixture, Bound) {
        let (fixture, db) = HranaFixture::sqlite_backed_database(&self.f.store_path).await;
        let store = GuildDataStore::from_parts_for_test(db, self.store.expected.clone(), None);
        (
            fixture,
            Bound {
                store,
                scope: self.scope.clone(),
            },
        )
    }

    async fn remote_delayed(&self) -> (HranaFixture, Bound) {
        let (fixture, db) = HranaFixture::delayed_database(
            &self.f.store_path,
            Duration::ZERO,
            Duration::from_secs(5),
        )
        .await;
        let store = GuildDataStore::from_parts_for_test(db, self.store.expected.clone(), None);
        (
            fixture,
            Bound {
                store,
                scope: self.scope.clone(),
            },
        )
    }
}

impl Bound {
    fn s(&self) -> GuildDataScope {
        self.scope.clone()
    }

    async fn init(&self, at: i64) -> MemberSyncStatus {
        self.store
            .initialize_member_directory(self.s(), 42, at)
            .await
            .unwrap()
    }

    async fn join(&self, user: i64, joined_at: Option<i64>, at: i64) -> MemberUpsertOutcome {
        self.observe(observed(user, joined_at, at)).await
    }

    async fn observe(&self, obs: MemberObservation) -> MemberUpsertOutcome {
        self.store.observe_member(self.s(), obs).await.unwrap()
    }

    async fn depart(&self, user: i64, at: i64) -> Option<MemberDeparture> {
        self.store.depart_member(self.s(), user, at).await.unwrap()
    }

    async fn depart_checked(
        &self,
        user: i64,
        at: i64,
        joined_at: Option<i64>,
    ) -> MemberDepartureDecision {
        self.store
            .depart_member_checked(self.s(), user, at, joined_at)
            .await
            .unwrap()
    }

    async fn ban(&self, user: i64, at: i64) -> bool {
        self.store.observe_ban(self.s(), user, at).await.unwrap()
    }

    async fn unban(&self, user: i64, at: i64) -> bool {
        self.store.observe_unban(self.s(), user, at).await.unwrap()
    }

    async fn ban_id(&self, user: i64, at: i64, username: &str, global: Option<&str>) {
        self.store
            .observe_ban_with_identity(
                self.s(),
                user,
                at,
                username.into(),
                global.map(str::to_owned),
            )
            .await
            .unwrap();
    }

    async fn unban_id(&self, user: i64, at: i64, username: &str, global: Option<&str>) {
        self.store
            .observe_unban_with_identity(
                self.s(),
                user,
                at,
                username.into(),
                global.map(str::to_owned),
            )
            .await
            .unwrap();
    }

    async fn member(&self, user: i64) -> MemberProfile {
        self.try_member(user).await.unwrap()
    }

    async fn try_member(&self, user: i64) -> Option<MemberProfile> {
        self.store.get_member(self.s(), user).await.unwrap()
    }

    async fn status(&self, at: i64) -> MemberSyncStatus {
        self.store
            .member_sync_status(self.s(), 42, at)
            .await
            .unwrap()
    }

    async fn dashboard_status(&self, at: i64) -> MemberSyncStatus {
        self.store
            .member_sync_dashboard_status(self.s(), at)
            .await
            .unwrap()
    }

    async fn worker_status(&self, at: i64) -> MemberSyncStatus {
        self.store
            .member_sync_worker_status(self.s(), 42, at)
            .await
            .unwrap()
    }

    async fn totals(&self) -> DirectoryTotals {
        self.store.directory_totals(self.s()).await.unwrap()
    }

    async fn totals_at(&self, names: Vec<i64>, at: i64) -> (DirectoryTotals, Vec<(i64, String)>) {
        self.store
            .directory_totals_with_names_at(self.s(), names, at)
            .await
            .unwrap()
    }

    async fn claim(&self, at: i64) -> MemberSyncClaim {
        self.try_claim(at).await.unwrap()
    }

    async fn try_claim(&self, at: i64) -> Option<MemberSyncClaim> {
        self.store
            .claim_member_sync(self.s(), 42, "worker".into(), at, 90_000)
            .await
            .unwrap()
    }

    async fn commit(&self, claim: MemberSyncClaim, p: MemberSyncPage, at: i64) -> MemberSyncStatus {
        self.try_commit(claim, p, at).await.unwrap()
    }

    async fn try_commit(
        &self,
        claim: MemberSyncClaim,
        p: MemberSyncPage,
        at: i64,
    ) -> Result<MemberSyncStatus> {
        self.store.commit_member_page(self.s(), claim, p, at).await
    }

    async fn commit_empty(&self, phase: MemberSyncPhase, at: i64) -> MemberSyncStatus {
        let claim = self.claim(at).await;
        assert_eq!(claim.phase, phase);
        let p = page(phase, claim.cursor.clone(), true);
        self.commit(claim, p, at + 1).await
    }

    async fn defer(&self, claim: MemberSyncClaim, reason: &str, next_at: i64, at: i64) {
        self.store
            .defer_member_sync(self.s(), claim, reason.into(), next_at, at)
            .await
            .unwrap();
    }

    async fn action(&self, act: MemberSyncAction, key: &str, at: i64) -> MemberSyncStatus {
        self.try_action(act, key, at).await.unwrap()
    }

    async fn try_action(
        &self,
        act: MemberSyncAction,
        key: &str,
        at: i64,
    ) -> Result<MemberSyncStatus> {
        self.store
            .member_sync_action(self.s(), 42, act, key.into(), at)
            .await
    }

    async fn backfill(&self) {
        assert!(
            self.store
                .backfill_member_case_index(self.s(), 42, 100)
                .await
                .unwrap()
        );
    }

    async fn mark_gap(&self, gap: CoverageGap<'_>, at: i64) {
        self.try_mark_gap(gap, at).await.unwrap();
    }

    async fn try_mark_gap(&self, gap: CoverageGap<'_>, at: i64) -> Result<()> {
        self.store
            .mark_member_reconciliation_needed(self.s(), gap, at)
            .await
    }

    async fn mark_observed_gap(&self, reason: &'static str, at: i64) {
        self.mark_gap(CoverageGap::Observed(reason), at).await;
    }

    async fn claim_audit(&self, at: i64) -> MemberAuditRecoveryClaim {
        self.store
            .claim_member_audit_recovery(self.s(), 42, "worker".into(), at, 90_000)
            .await
            .unwrap()
            .unwrap()
    }

    async fn commit_audit(
        &self,
        claim: MemberAuditRecoveryClaim,
        audits: Vec<MemberAuditSnapshot>,
        next_cursor: Option<String>,
        terminal: bool,
        at: i64,
    ) {
        self.store
            .commit_member_audit_recovery_page(
                self.s(),
                claim,
                audits,
                (next_cursor, terminal),
                at,
                15_000,
            )
            .await
            .unwrap();
    }

    async fn finish_audit_recovery(&self, now_ms: i64) {
        // One terminal ban page, then one terminal unban page.
        for step in 0..2 {
            let at = now_ms + step * 20_000;
            let claim = self.claim_audit(at).await;
            self.commit_audit(claim, vec![], None, true, at + 1).await;
        }
    }

    async fn finish_empty_reconcile(&self, start: i64, audit_start: i64) {
        for (index, phase) in [
            MemberSyncPhase::Members,
            MemberSyncPhase::Bans,
            MemberSyncPhase::Verify,
            MemberSyncPhase::Audit,
            MemberSyncPhase::Audit,
        ]
        .into_iter()
        .enumerate()
        {
            let now = start + index as i64 * 15_001;
            let claim = self.claim(now).await;
            assert_eq!(claim.phase, phase);
            if phase == MemberSyncPhase::Audit {
                assert_eq!(claim.not_before_ms, Some(audit_start - 45 * 86_400_000));
            }
            let p = page(phase, claim.cursor.clone(), true);
            self.commit(claim, p, now + 1).await;
        }
    }

    async fn auto_reconcile(&self, at: i64) -> bool {
        self.store
            .enqueue_automatic_member_reconcile(self.s(), 42, at)
            .await
            .unwrap()
    }

    async fn queue_check(&self, user: i64, kind: MemberVerifyKind, reason: &'static str, at: i64) {
        self.store
            .queue_member_target_check(self.s(), user, kind, reason, at)
            .await
            .unwrap();
    }

    async fn next_check(&self, at: i64) -> Option<MemberTargetCheck> {
        self.store
            .next_member_target_check(self.s(), at)
            .await
            .unwrap()
    }

    async fn settle_member_check(
        &self,
        check: &MemberTargetCheck,
        member: Option<MemberObservation>,
        at: i64,
    ) -> Option<MemberDeparture> {
        self.store
            .settle_member_target_check(
                self.s(),
                check.clone(),
                member_verification(check, member),
                at,
            )
            .await
            .unwrap()
    }

    async fn settle_ban_check(&self, check: &MemberTargetCheck, present: bool, at: i64) {
        self.store
            .settle_member_target_check(
                self.s(),
                check.clone(),
                ban_verification(check, present),
                at,
            )
            .await
            .unwrap();
    }

    async fn next_cleanup(&self, at: i64) -> Option<MemberCleanupCandidate> {
        self.store
            .next_member_cleanup_candidate(self.s(), at)
            .await
            .unwrap()
    }

    async fn settle_cleanup(&self, cand: MemberCleanupCandidate, banned: bool, at: i64) {
        self.store
            .settle_member_cleanup(self.s(), cand, banned, at)
            .await
            .unwrap();
    }

    async fn record_case(&self, id: CaseId, data: CaseData) -> RecordCase {
        self.store
            .record_case(self.s(), id, data, CaseLimits::default())
            .await
            .unwrap()
    }

    async fn record_app_case(
        &self,
        action: CaseAction,
        outcome: CaseOutcome,
        subject: i64,
        at: i64,
        reason: Option<&str>,
    ) -> (CaseId, CaseSource) {
        let source = CaseSource::Application {
            operation_id: CaseId::new(),
        };
        let id = CaseId::new();
        let data = case_data(source.clone(), action, outcome, subject, at, reason);
        self.record_case(id.clone(), data).await;
        (id, source)
    }

    async fn record_audit_case(
        &self,
        entry_id: i64,
        action: CaseAction,
        subject: i64,
        at: i64,
    ) -> CaseId {
        let id = CaseId::new();
        let data = case_data(
            CaseSource::DiscordAudit { entry_id },
            action,
            CaseOutcome::Succeeded,
            subject,
            at,
            None,
        );
        self.record_case(id.clone(), data).await;
        id
    }

    async fn link_audit(&self, case_id: CaseId, source: CaseSource, entry_id: i64) {
        self.store
            .link_case_source(
                self.s(),
                case_id,
                source,
                CaseSource::DiscordAudit { entry_id },
            )
            .await
            .unwrap();
    }

    async fn history(&self, user: i64, limit: u32) -> MemberHistoryPage {
        self.store
            .member_history(self.s(), user, None, limit)
            .await
            .unwrap()
    }

    async fn case_entries(&self, user: i64, limit: u32) -> Result<(Vec<MemberHistoryEntry>, bool)> {
        self.store
            .member_case_entries(self.s(), user, limit, CaseLimits::default())
            .await
    }

    async fn list(&self, q: MemberQuery) -> MemberPage {
        self.store.list_members(self.s(), q).await.unwrap()
    }

    async fn search(&self, q: Option<&str>, status: MemberStatusFilter) -> MemberPage {
        self.list(search_query(q, status)).await
    }

    async fn close(&self) {
        self.store.close_membership(self.s()).await.unwrap();
    }

    async fn member_write(&self, stmts: &[&str]) {
        let stmts: Vec<String> = stmts.iter().map(|s| (*s).to_owned()).collect();
        self.store
            .test_db()
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                tx.ensure_mutation_receipt()?;
                for sql in &stmts {
                    tx.member_execute(sql, ())?;
                }
                tx.commit()
            })
            .await
            .unwrap();
    }

    async fn exec_batch(&self, sql: &str) {
        let sql = sql.to_owned();
        self.store
            .test_db()
            .with_conn(move |conn| conn.execute_batch_bounded(&sql, SCHEMA_BATCH_LIMIT))
            .await
            .unwrap();
    }

    async fn query_one<T: ColVal>(&self, sql: &str) -> T {
        let sql = sql.to_owned();
        self.store
            .test_db()
            .with_conn(move |conn| conn.query_row(&sql, (), T::from_row))
            .await
            .unwrap()
    }

    async fn query_opt<T: ColVal>(&self, sql: &str) -> Option<T> {
        let sql = sql.to_owned();
        self.store
            .test_db()
            .with_conn(move |conn| {
                let tx = conn.transaction_primary_snapshot()?;
                let row = tx.query_row(&sql, (), T::from_row).optional()?;
                tx.finish_read()?;
                Ok(row)
            })
            .await
            .unwrap()
    }

    async fn stay_count(&self, user: i64) -> i64 {
        self.query_one(&format!(
            "SELECT COUNT(*) FROM guild_member_stays WHERE guild_id=10 AND user_id={user}"
        ))
        .await
    }

    async fn stay_ended_unknown(&self, user: i64) -> bool {
        self.query_one(&format!(
            "SELECT ended_unknown FROM guild_member_stays WHERE guild_id=10 AND user_id={user}"
        ))
        .await
    }

    async fn mark_complete(&self, completed_at: i64, backfill_done: bool) {
        let bf = if backfill_done {
            ",case_backfill_done=1"
        } else {
            ""
        };
        self.member_write(&[
            &format!("UPDATE guild_member_seed SET initial_completed_at_ms={completed_at}{bf} WHERE guild_id=10"),
            "UPDATE guild_member_sync SET phase='complete',status='complete',lease_owner=NULL,lease_until_ms=NULL WHERE guild_id=10",
        ])
        .await;
    }

    async fn set_estimate(
        &self,
        member_count: i64,
        page_size: u16,
        active_guild_count: u32,
        now_ms: i64,
    ) {
        self.store
            .set_initial_member_estimate(
                self.s(),
                42,
                MemberInitialEstimate {
                    member_count,
                    page_size,
                    pace_ms: 15_000,
                    active_guild_count,
                    now_ms,
                },
            )
            .await
            .unwrap();
    }
}

async fn claim_bot(catalog: &Db, owner: &str, expires_at_ms: i64) {
    assert!(
        claim_active_bot(
            catalog,
            owner,
            expires_at_ms,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .await
        .unwrap()
    );
}

async fn initialized() -> (Fixture, GuildDataStore, GuildDataScope) {
    let (f, store, scope) = ready().await;
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    (f, store, scope)
}

fn case_data(
    source: CaseSource,
    action: CaseAction,
    outcome: CaseOutcome,
    subject_id: i64,
    occurred_at_ms: i64,
    reason: Option<&str>,
) -> CaseData {
    CaseData {
        redacted: Default::default(),
        ban_attempt_tag: None,
        source,
        action,
        outcome,
        subject_id,
        actor_id: Some(42),
        occurred_at_ms,
        reason: reason.map(str::to_owned),
        evidence: CaseEvidence::Unavailable,
    }
}

fn app_case_data(
    action: CaseAction,
    subject_id: i64,
    occurred_at_ms: i64,
    reason: Option<String>,
) -> CaseData {
    case_data(
        CaseSource::Application {
            operation_id: CaseId::new(),
        },
        action,
        CaseOutcome::Succeeded,
        subject_id,
        occurred_at_ms,
        reason.as_deref(),
    )
}

fn search_query(q: Option<&str>, status: MemberStatusFilter) -> MemberQuery {
    MemberQuery {
        q: q.map(str::to_owned),
        status,
        joined_from_ms: None,
        joined_to_ms: None,
        sort: MemberSort::Joined,
        descending: true,
        after: None,
        limit: 50,
        include_total: false,
    }
}

fn ban_snap(user_id: i64, username: Option<&str>, reason: Option<&str>) -> MemberBanSnapshot {
    MemberBanSnapshot {
        user_id,
        username: username.map(str::to_owned),
        global_name: None,
        reason: reason.map(str::to_owned),
    }
}

fn audit_snap(
    entry_id: i64,
    user_id: i64,
    executor_id: Option<i64>,
    action: MemberAuditAction,
    occurred_at_ms: i64,
    reason: Option<&str>,
) -> MemberAuditSnapshot {
    MemberAuditSnapshot {
        entry_id,
        user_id,
        executor_id,
        action,
        occurred_at_ms,
        reason: reason.map(str::to_owned),
    }
}

fn ban_verification(check: &MemberTargetCheck, present: bool) -> MemberVerification {
    MemberVerification {
        user_id: check.user_id,
        revision: check.revision,
        kind: MemberVerifyKind::Ban,
        present,
        member: None,
        ban: present.then(|| ban_snap(check.user_id, None, None)),
    }
}

fn is_sync_err(err: &anyhow::Error, pred: impl FnOnce(&MemberSyncError) -> bool) -> bool {
    err.downcast_ref::<MemberSyncError>().is_some_and(pred)
}

fn is_tenant_err(err: &anyhow::Error, pred: impl FnOnce(&TenantDataError) -> bool) -> bool {
    err.downcast_ref::<TenantDataError>().is_some_and(pred)
}

#[tokio::test]
async fn shared_store_member_cleanup_and_erasure_preserve_the_other_guild() {
    let d = Dir::completed_backfilled().await;
    let other = d.add_guild(20, ENROLLMENT_B, 200).await;
    other.init(1_000).await;

    let shared_user = 77;
    d.join(shared_user, Some(500), 1_000).await;
    d.depart(shared_user, 2_500).await;
    // A second member keeps data in the first guild for the erasure step.
    d.join(78, Some(800), 1_000).await;
    other.join(shared_user, Some(900), 1_000).await;
    other.ban(shared_user, 3_000).await;
    let ban = other
        .record_audit_case(123, CaseAction::Ban, shared_user, 3_000)
        .await;

    let assert_neighbor = async |after: &str| {
        let retained = other
            .try_member(shared_user)
            .await
            .unwrap_or_else(|| panic!("neighbor's member missing {after}"));
        assert!(
            retained.ever_banned && retained.is_banned,
            "neighbor's ban changed {after}"
        );
        assert_eq!(
            retained.joined_at_ms,
            Some(900),
            "neighbor's join changed {after}"
        );
        let history = other.history(shared_user, 10).await;
        assert!(
            history
                .entries
                .iter()
                .any(|e| e.kind == "join" && e.joined_at_ms == Some(900)),
            "neighbor's stay missing {after}",
        );
        assert!(
            history
                .entries
                .iter()
                .any(|e| e.kind == "ban" && e.case_id.as_deref() == Some(ban.as_str())),
            "neighbor's ban history missing {after}",
        );
        let mut q = search_query(None, MemberStatusFilter::All);
        q.sort = MemberSort::UserId;
        q.descending = false;
        q.limit = 10;
        q.include_total = true;
        let page = other.list(q).await;
        assert_eq!(page.total, Some(1), "neighbor's count {after}");
        assert_eq!(page.members.len(), 1, "neighbor's page {after}");
        assert_eq!(page.members[0].user_id, "77", "neighbor's member {after}");
    };
    let departed = d.member(shared_user).await;
    assert!(!departed.is_current && !departed.ever_banned);
    assert_eq!(departed.joined_at_ms, Some(500));
    assert_neighbor("before cleanup").await;

    // Ordinary departures are eligible at five minutes, not a millisecond sooner.
    assert!(d.next_cleanup(302_499).await.is_none());
    let candidate = d.next_cleanup(302_500).await.unwrap();
    assert_eq!(candidate.user_id, shared_user);
    d.settle_cleanup(candidate, false, 302_501).await;
    assert!(d.try_member(shared_user).await.is_none());
    assert!(d.try_member(78).await.is_some());
    assert_neighbor("after cleanup").await;

    d.close().await;
    assert!(d.store.erase_closed_scope(d.scope.clone()).await.unwrap());
    // A public lookup refuses the erased scope, so inspect the target rows directly.
    let remaining: i64 = d
        .query_one("SELECT COUNT(*) FROM guild_member_directory WHERE guild_id=10")
        .await;
    assert_eq!(
        remaining, 0,
        "erasure must remove the closed guild's member"
    );
    assert_neighbor("after erasure").await;
}

#[tokio::test]
async fn member_orders_seek_the_scoped_indexes_after_schema_21_upgrade() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    GuildDataStore::create_historical_store(f.options(), reg.clone(), 21).unwrap();
    let raw = Connection::open(&f.store_path).unwrap();
    raw.execute_batch_bounded(
        "WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM ids WHERE id<4096)
         INSERT INTO guild_member_directory (
             guild_id, enrollment_id, user_id, username, search_text, is_current, is_banned,
             ever_banned, joined_at_ms, observed_at_ms
         ) SELECT 10, 'members', id, printf('Member %04d', id), printf('member %04d', id),
             id%4=0, id%4=1, id%4 IN (1,2), 1000+id/4, 3000 FROM ids",
        SCHEMA_BATCH_LIMIT,
    )
    .unwrap();
    drop(raw);

    let store = GuildDataStore::initialize(f.options(), reg).unwrap();
    store
        .test_db()
        .with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT count(*) FROM guild_member_directory WHERE name_sort_key LIKE 'member %'",
                (),
                |row| Ok(row.get(0)?),
            )?;
            assert_eq!(count, 4096);

            for status in [
                MemberStatusFilter::All,
                MemberStatusFilter::Current,
                MemberStatusFilter::Banned,
                MemberStatusFilter::PreviouslyBanned,
            ] {
                for (sort, key, boundary) in [
                    (
                        MemberSort::Name,
                        Value::Text("member 2048".into()),
                        "(name_sort_key,user_id)",
                    ),
                    (MemberSort::UserId, Value::Integer(2048), "user_id"),
                    (
                        MemberSort::Joined,
                        Value::Integer(1512),
                        "(joined_sort_key,user_id)",
                    ),
                    (
                        MemberSort::Status,
                        Value::Integer(1),
                        "(status_sort_key,user_id)",
                    ),
                ] {
                    for descending in [false, true] {
                        for has_after in [false, true] {
                            let query = MemberQuery {
                                q: Some("member".into()),
                                status,
                                joined_from_ms: Some(1000),
                                joined_to_ms: Some(2200),
                                sort,
                                descending,
                                after: has_after.then(|| MemberListAnchor {
                                    key: match &key {
                                        Value::Text(name) => MemberSortValue::Name(name.clone()),
                                        Value::Integer(number) => MemberSortValue::Number(*number),
                                        _ => unreachable!(),
                                    },
                                    user_id: 2048,
                                }),
                                limit: 50,
                                include_total: false,
                            };
                            let mut stmt =
                                conn.prepare(&format!("EXPLAIN QUERY PLAN {}", query.sql()))?;
                            let plan = stmt
                                .query_map(
                                    params![
                                        10,
                                        "members",
                                        "member",
                                        None::<i64>,
                                        1000,
                                        2200,
                                        key.clone(),
                                        2048,
                                        51
                                    ],
                                    |row| Ok(row.get::<String>(3)?),
                                )?
                                .collect::<Result<Vec<_>>>()?;
                            assert_eq!(plan.len(), 1, "{query:?}: {plan:?}");
                            let detail = &plan[0];
                            assert!(
                                detail.starts_with("SEARCH guild_member_directory USING INDEX "),
                                "{query:?}: {detail}"
                            );
                            assert!(
                                detail.contains("guild_id=? AND enrollment_id=?"),
                                "{query:?}: {detail}"
                            );
                            if has_after {
                                let op = if descending { '<' } else { '>' };
                                assert!(
                                    detail.contains(&format!("{boundary}{op}")),
                                    "{query:?}: {detail}"
                                );
                            }
                        }
                    }
                }
            }
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn member_name_sort_key_skips_empty_names_after_schema_22_upgrade() {
    let f = Fixture::new();
    let reg = f.registration(StoreId::new(), StorePolicy::Shared).await;
    GuildDataStore::create_historical_store(f.options(), reg.clone(), 22).unwrap();
    let raw = Connection::open(&f.store_path).unwrap();
    let mut expected = Vec::new();
    for nickname in [None, Some(""), Some("Zulu")] {
        for global in [None, Some(""), Some("ÉLI")] {
            for username in [None, Some(""), Some("Alpha")] {
                let id = 11 + expected.len() as i64;
                raw.execute_bounded(
                    "INSERT INTO guild_member_directory
                       (guild_id,enrollment_id,user_id,username,global_name,nickname,is_current,observed_at_ms)
                     VALUES (10,'members',?1,?2,?3,?4,1,3000)",
                    params![id, username, global, nickname], SCHEMA_BATCH_LIMIT,
                ).unwrap();
                let key = [nickname, global, username]
                    .into_iter()
                    .flatten()
                    .find(|name| !name.is_empty())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| id.to_string());
                expected.push((id, key));
            }
        }
    }
    expected.sort_by(|(aid, a), (bid, b)| a.cmp(b).then(aid.cmp(bid)));
    drop(raw);

    let store = GuildDataStore::initialize(f.options(), reg).unwrap();
    store
        .test_db()
        .with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT user_id, name_sort_key FROM guild_member_directory
                 INDEXED BY guild_member_sort_current_name
                 WHERE guild_id=10 AND enrollment_id='members' AND is_current=1
                 ORDER BY name_sort_key, user_id",
            )?;
            let rows = stmt
                .query_map((), |row| Ok((row.get::<i64>(0)?, row.get::<String>(1)?)))?
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(rows, expected);
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn version_eight_upgrade_admits_existing_enrollment_once() {
    let legacy_payload = r#"{"source":{"discord_audit":{"entry_id":"99"}},"action":"ban","outcome":"succeeded","subject_id":"77","actor_id":null,"occurred_at_ms":900,"reason":"legacy","evidence":"unavailable"}"#;
    let old_app_unban = r#"{"source":{"application":{"operation_id":"dddddddddddddddddddddddddddddddd"}},"action":"unban","outcome":"succeeded","subject_id":"78","actor_id":null,"occurred_at_ms":901,"reason":null,"evidence":"unavailable"}"#;
    let d = Dir::upgraded_from(
        8,
        &format!(
            "INSERT INTO guild_cases(guild_id,enrollment_id,case_id,source_key,payload,deleted) VALUES
             (10,'{ENROLLMENT_A}','cccccccccccccccccccccccccccccccc','discord:99','{legacy_payload}',0),
             (10,'{ENROLLMENT_A}','dddddddddddddddddddddddddddddddd','app:dddddddddddddddddddddddddddddddd','{old_app_unban}',0);"
        ),
    )
    .await;
    assert_eq!(d.init(1_000).await.status, "queued");
    d.backfill().await;
    assert!(d.member(77).await.ever_banned);
    assert!(
        d.try_member(78).await.is_none(),
        "ambiguous historical application unban does not prove a ban"
    );
    assert_eq!(
        d.history(78, 50).await.entries.len(),
        1,
        "case remains in the timeline"
    );
    assert_eq!(d.history(77, 50).await.entries.len(), 1);
    d.member_write(&[
        "UPDATE guild_cases SET deleted=1,payload=NULL WHERE guild_id=10 AND case_id='cccccccccccccccccccccccccccccccc'",
    ])
    .await;
    assert!(d.history(77, 50).await.entries.is_empty());
    d.member_write(&[
        "DELETE FROM guild_member_sync WHERE guild_id=10",
        "DELETE FROM guild_member_seed WHERE guild_id=10",
    ])
    .await;
    assert_eq!(d.init(2_000).await.status, "needs_attention");
}

fn page(phase: MemberSyncPhase, cursor: Option<String>, terminal: bool) -> MemberSyncPage {
    MemberSyncPage {
        phase,
        expected_cursor: cursor,
        next_cursor: None,
        members: vec![],
        bans: vec![],
        audits: vec![],
        verification: None,
        terminal,
        total_estimate: Some(2),
        page_size: 100,
        pace_ms: 15_000,
        active_guild_count: 1,
    }
}

#[tokio::test]
async fn long_request_lease_commits_member_and_audit_pages_after_ninety_seconds() {
    let d = Dir::init().await;
    let claim = d
        .store
        .claim_member_sync(d.scope.clone(), 42, "worker".into(), 1_000, 150_000)
        .await
        .unwrap()
        .unwrap();
    d.commit(claim, page(MemberSyncPhase::Members, None, true), 121_000)
        .await;

    // The separate audit recovery lane uses the same lease budget.
    d.mark_complete(121_001, false).await;
    d.mark_observed_gap("gateway_gap", 122_000).await;
    let audit = d
        .store
        .claim_member_audit_recovery(d.scope.clone(), 42, "worker".into(), 122_000, 150_000)
        .await
        .unwrap()
        .unwrap();
    d.commit_audit(audit, vec![], None, true, 242_000).await;
}

#[tokio::test]
async fn one_time_seed_batch_search_and_missing_checkpoint_fail_closed() {
    let d = Dir::ready().await;
    assert_eq!(d.init(1_000).await.status, "queued");
    let claim = d.claim(1_000).await;
    let mut first = page(MemberSyncPhase::Members, None, false);
    first.members = vec![
        MemberObservation {
            username: Some(Some("Alpha".into())),
            nickname: Some(Some("Émoji 🐇".into())),
            ..observed(9_007_199_254_740_993, Some(500), 1_000)
        },
        MemberObservation {
            username: Some(Some("Second".into())),
            ..observed(9_007_199_254_740_994, None, 1_000)
        },
    ];
    first.next_cursor = Some("9007199254740994".into());
    assert_eq!(d.commit(claim, first, 1_001).await.processed, 2);
    for q in ["éMOJI", "9007199254740993", "<@!9007199254740993>"] {
        let found = d.search(Some(q), MemberStatusFilter::Current).await;
        assert_eq!(found.members.len(), 1, "query {q}");
        assert_eq!(found.members[0].user_id, "9007199254740993");
    }
    d.commit_empty(MemberSyncPhase::Members, 16_001).await;
    let bans = d.claim(31_002).await;
    let mut ban_page = page(MemberSyncPhase::Bans, bans.cursor.clone(), true);
    ban_page.bans.push(ban_snap(
        9_007_199_254_740_993,
        Some("Alpha"),
        Some("known current reason"),
    ));
    d.commit(bans, ban_page, 31_003).await;
    let after_ban = d.search(Some("éMOJI"), MemberStatusFilter::Banned).await;
    assert_eq!(
        after_ban.members.len(),
        1,
        "ban snapshot must preserve nickname search"
    );
    assert_eq!(
        after_ban.members[0].current_ban_reason.as_deref(),
        Some("known current reason")
    );
    d.backfill().await;
    let ban_audit = d.commit_empty(MemberSyncPhase::Audit, 46_003).await;
    assert_eq!(ban_audit.phase.as_deref(), Some("audit"));
    let unban_claim = d.claim(61_004).await;
    assert_eq!(unban_claim.cursor.as_deref(), Some("unban:"));
    let completed = d
        .commit(
            unban_claim.clone(),
            page(MemberSyncPhase::Audit, unban_claim.cursor, true),
            61_005,
        )
        .await;
    assert_eq!(completed.initial_completed_at, Some(61_005));
    assert_eq!(completed.status, "complete");
    assert!(d.try_claim(100_000).await.is_none());
    assert_eq!(d.init(200_000).await.initial_completed_at, Some(61_005));
    d.member_write(&[
        "DELETE FROM guild_member_sync WHERE guild_id=10",
        "DELETE FROM guild_member_seed WHERE guild_id=10",
    ])
    .await;
    assert_eq!(d.init(300_000).await.status, "needs_attention");
}

#[tokio::test]
async fn ban_retains_stay_and_same_state_delivery_remains_unresolved_observation() {
    let d = Dir::init().await;
    d.observe(MemberObservation {
        username: Some(Some("join".into())),
        ..observed(77, Some(500), 1_000)
    })
    .await;
    assert!(d.ban(77, 2_000).await);
    assert!(d.ban(77, 2_001).await);
    let banned = d.member(77).await;
    assert!(banned.is_banned && !banned.is_current && banned.departed_at_ms.is_none());
    assert!(d.stay_ended_unknown(77).await);
    assert_eq!(
        d.depart(77, 3_000).await.unwrap().completed_stay_ms,
        Some(2_500)
    );
    assert!(!d.stay_ended_unknown(77).await);
    assert!(d.unban(77, 4_000).await);
    d.backfill().await;
    assert!(d.next_cleanup(10_000_000).await.is_none());
    assert!(
        d.next_check(10_000_000).await.is_none(),
        "retained member must not be queued for departure cleanup"
    );
    assert!(d.ban(77, 5_000).await);
    assert!(d.member(77).await.ever_banned);
}

#[tokio::test]
async fn pending_ban_fences_cleanup_until_verified_or_failed() {
    let d = Dir::init().await;
    d.mark_complete(2_000, true).await;
    d.join(91, Some(500), 1_000).await;
    d.depart(91, 3_000).await;
    let candidate = d.next_cleanup(400_000).await.unwrap();
    let operation = ENROLLMENT_B.to_string();
    d.store
        .begin_member_ban_attempt(d.scope.clone(), 91, operation.clone(), 400_001)
        .await
        .unwrap();
    assert!(d.next_cleanup(400_002).await.is_none());
    assert!(
        d.store
            .settle_member_cleanup(d.scope.clone(), candidate, false, 400_002)
            .await
            .is_err()
    );
    d.store
        .finish_member_ban_attempt(
            d.scope.clone(),
            91,
            &operation,
            CaseOutcome::Uncertain,
            400_003,
        )
        .await
        .unwrap();
    assert!(d.next_cleanup(400_004).await.is_none());
    let pending = d
        .store
        .next_member_pending_ban_verification(d.scope.clone(), 700_001)
        .await
        .unwrap()
        .unwrap();
    d.store
        .settle_member_pending_ban_verification(d.scope.clone(), pending, false, 700_002)
        .await
        .unwrap();
    let candidate = d.next_cleanup(1_100_002).await.unwrap();
    d.settle_cleanup(candidate, false, 1_100_002).await;
    assert!(d.try_member(91).await.is_none());
    d.store
        .begin_member_ban_attempt(d.scope.clone(), 92, operation.clone(), 2_000_000)
        .await
        .unwrap();
    d.store
        .finish_member_ban_attempt(
            d.scope.clone(),
            92,
            &operation,
            CaseOutcome::Succeeded,
            2_000_001,
        )
        .await
        .unwrap();
    assert!(d.member(92).await.ever_banned);
}

pub(super) fn observed(
    user_id: i64,
    joined_at_ms: Option<i64>,
    observed_at_ms: i64,
) -> MemberObservation {
    MemberObservation {
        user_id,
        username: None,
        global_name: None,
        nickname: None,
        joined_at_ms,
        observed_at_ms,
        is_join: true,
    }
}

async fn complete_for_checks(store: &GuildDataStore, scope: &GuildDataScope) {
    store
        .initialize_member_directory(scope.clone(), 42, 1_000)
        .await
        .unwrap();
    store
        .test_db()
        .with_conn(|conn| {
            let mut tx = conn.transaction_primary_write()?;
            tx.ensure_mutation_receipt()?;
            tx.member_execute(
                "UPDATE guild_member_seed SET initial_completed_at_ms=2000 WHERE guild_id=10",
                (),
            )?;
            tx.member_execute(
                "UPDATE guild_member_sync SET phase='complete',status='complete' WHERE guild_id=10",
                (),
            )?;
            tx.commit()
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn directory_totals_report_import_and_gap_coverage() {
    let d = Dir::ready().await;
    assert_eq!(d.totals().await.coverage, DirectoryCoverage::NotStarted);
    let pending = d.status(1_000).await;
    assert_eq!(pending.coverage, DirectoryCoverage::NotStarted);
    assert!(pending.run_id.is_none());
    let now = 1_000;
    d.init(now).await;
    d.join(77, Some(900), 1_500).await;
    let (importing, _) = d.totals_at(Vec::new(), now).await;
    assert_eq!((importing.current, importing.known), (1, 1));
    assert_eq!(importing.coverage, DirectoryCoverage::Importing);
    d.member_write(&[
        "UPDATE guild_member_seed SET initial_completed_at_ms=2000 WHERE guild_id=10",
    ])
    .await;
    let complete = d.totals().await;
    assert_eq!(
        (complete.current, complete.coverage),
        (1, DirectoryCoverage::Complete)
    );
    d.mark_observed_gap("gateway_gap", 3_000).await;
    let gap = d.totals().await;
    assert_eq!(
        (gap.current, gap.coverage),
        (1, DirectoryCoverage::Uncertain)
    );
    assert_eq!(gap.reconciliation_reason.as_deref(), Some("gateway_gap"));
    assert_eq!(gap.gap_at, Some(3_000));
}

#[tokio::test]
async fn initial_import_stall_uses_the_latest_progress_and_expected_pace() {
    let d = Dir::ready().await;
    let hour_ms = 60 * 60 * 1_000;
    let start = 1_000;
    d.init(start).await;
    let boundary = start + hour_ms;
    assert_eq!(
        d.status(boundary).await.coverage,
        DirectoryCoverage::Importing
    );
    let stalled = d.status(boundary + 1).await;
    assert_eq!(stalled.coverage, DirectoryCoverage::Stalled);
    assert_eq!(stalled.status, "queued");
    assert_eq!(
        stalled.status_reason.as_deref(),
        Some("Initial import has not made progress within its expected interval")
    );
    assert_eq!(stalled.next_attempt_at, Some(start));
    let (totals, _) = d.totals_at(Vec::new(), boundary + 1).await;
    assert_eq!(totals.coverage, DirectoryCoverage::Stalled);
    assert_eq!(totals.status_reason, stalled.status_reason);
    assert_eq!(totals.next_attempt_at, Some(start));

    let claim = d.claim(start).await;
    let expired = d.status(boundary + 1).await;
    assert_eq!(expired.coverage, DirectoryCoverage::Stalled);
    assert_eq!(
        expired.status_reason.as_deref(),
        Some("worker unavailable; waiting for a new claim")
    );
    let mut first_page = page(MemberSyncPhase::Members, None, false);
    first_page.members.push(observed(77, Some(900), start + 1));
    first_page.next_cursor = Some("77".into());
    first_page.pace_ms = hour_ms;
    let progress_at = start + 1;
    d.commit(claim, first_page, progress_at).await;
    for (age, expected) in [
        (hour_ms + 1, DirectoryCoverage::Importing),
        (2 * hour_ms, DirectoryCoverage::Importing),
        (2 * hour_ms + 1, DirectoryCoverage::Stalled),
    ] {
        let status = d.status(progress_at + age).await;
        assert_eq!(status.last_progress_at, Some(progress_at));
        assert_eq!(status.coverage, expected);
    }
}

#[tokio::test]
async fn directory_names_come_only_from_stored_rows_in_one_bounded_lookup() {
    let d = Dir::init().await;
    // A snowflake above JS MAX_SAFE_INTEGER must round-trip exactly.
    let big = 9_007_199_254_740_993_i64;
    for (id, username, global, nick) in [
        (77, Some("user77"), Some("Global 77"), Some("Nick 77")),
        (78, Some("user78"), Some("Global 78"), None),
        (big, Some("big"), None, Some("")),
        (79, None, None, None),
    ] {
        d.observe(MemberObservation {
            username: Some(username.map(str::to_owned)),
            global_name: Some(global.map(str::to_owned)),
            nickname: Some(nick.map(str::to_owned)),
            ..observed(id, Some(900), 1_500)
        })
        .await;
    }
    let (totals, mut names) = d
        .store
        .directory_totals_with_names(d.scope.clone(), vec![77, 78, big, 79, 80])
        .await
        .unwrap();
    names.sort();
    assert_eq!(totals.current, 4);
    assert_eq!(
        names,
        vec![
            (77, "Nick 77".to_owned()),
            (78, "Global 78".to_owned()),
            (big, "big".to_owned()),
        ],
        "nickname, then global name, then username; nameless and unknown IDs are omitted"
    );
    let (_, none) = d
        .store
        .directory_totals_with_names(d.scope.clone(), Vec::new())
        .await
        .unwrap();
    assert!(none.is_empty());
    let too_many = (1..=DIRECTORY_NAME_LOOKUP_LIMIT as i64 + 1).collect();
    assert!(
        d.store
            .directory_totals_with_names(d.scope.clone(), too_many)
            .await
            .is_err(),
        "the lookup stays bounded"
    );
    let profiles = d
        .store
        .member_profiles(d.scope.clone(), vec![77, 78, big, 79, 80])
        .await
        .unwrap();
    assert_eq!(
        profiles
            .iter()
            .map(|p| (p.user_id.clone(), p.username.clone(), p.global_name.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                "77".to_owned(),
                Some("user77".to_owned()),
                Some("Global 77".to_owned())
            ),
            (
                "78".to_owned(),
                Some("user78".to_owned()),
                Some("Global 78".to_owned())
            ),
            ("79".to_owned(), None, None),
            (big.to_string(), Some("big".to_owned()), None),
        ],
        "stored rows only, in ID order; unknown IDs are omitted"
    );
    assert!(
        d.store
            .member_profiles(d.scope.clone(), Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
    let too_many = (1..=DIRECTORY_PROFILE_LOOKUP_LIMIT as i64 + 1).collect();
    assert!(
        d.store
            .member_profiles(d.scope.clone(), too_many)
            .await
            .is_err()
    );
    assert!(
        d.store
            .member_profiles(d.scope.clone(), vec![0])
            .await
            .is_err()
    );

    d.close().await;
    let empty = d.store.member_profiles(d.scope.clone(), Vec::new()).await;
    assert!(
        is_tenant_err(&empty.unwrap_err(), |e| matches!(
            e,
            TenantDataError::Membership
        )),
        "empty reads must verify captured membership"
    );
}

#[tokio::test]
async fn display_names_read_only_name_columns_in_one_bounded_lookup() {
    let d = Dir::init().await;
    // A snowflake above JS MAX_SAFE_INTEGER must round-trip exactly.
    let big = 9_007_199_254_740_993_i64;
    for (id, username, global, nick) in [
        (77, Some("user77"), Some("Global 77"), Some("Nick 77")),
        (78, Some("user78"), Some("Global 78"), Some("")),
        (79, Some("user79"), Some(""), None),
        (80, Some(""), None, Some("Nick 80")),
        (81, Some(""), Some(""), Some("")),
        (big, Some("big"), None, None),
    ] {
        d.observe(MemberObservation {
            username: Some(username.map(str::to_owned)),
            global_name: Some(global.map(str::to_owned)),
            nickname: Some(nick.map(str::to_owned)),
            ..observed(id, Some(900), 1_500)
        })
        .await;
    }
    let (fixture, remote) = d.remote_sqlite().await;
    let ids = vec![big, 82, 81, 80, 79, 78, 77];
    let directory_reads = |statements: Vec<String>| {
        statements
            .into_iter()
            .filter(|sql| sql.contains("FROM guild_member_directory"))
            .collect::<Vec<_>>()
    };
    const NON_DISPLAY: [&str; 8] = [
        "is_current",
        "is_banned",
        "ever_banned",
        "joined_at_ms",
        "departed_at_ms",
        "observed_at_ms",
        "revision",
        "current_ban_reason",
    ];

    fixture.take_data_statements();
    let profiles = remote
        .store
        .member_profiles(remote.scope.clone(), ids.clone())
        .await
        .unwrap();
    let profile_sql = directory_reads(fixture.take_data_statements());
    assert_eq!(profile_sql.len(), 1, "{profile_sql:?}");
    for column in NON_DISPLAY {
        assert!(
            profile_sql[0].contains(column),
            "full profiles keep {column}: {}",
            profile_sql[0]
        );
    }

    let names = remote
        .store
        .member_display_names(remote.scope.clone(), ids.clone())
        .await
        .unwrap();
    let display_sql = directory_reads(fixture.take_data_statements());
    assert_eq!(display_sql.len(), 1, "one lookup: {display_sql:?}");
    // The remote client sends its normalized rendering of the statement.
    assert!(
        display_sql[0].starts_with(
            "SELECT user_id, username, global_name, nickname FROM guild_member_directory \
             WHERE guild_id = ?1 AND enrollment_id = ?2 AND"
        ),
        "{}",
        display_sql[0]
    );
    for column in NON_DISPLAY {
        assert!(
            !display_sql[0].contains(column),
            "display names must not read {column}: {}",
            display_sql[0]
        );
    }
    assert!(display_sql[0].contains("ORDER BY user_id"));

    let name = |id: i64, display: &str, username: Option<&str>| MemberDisplayName {
        user_id: id.to_string(),
        display_name: display.to_owned(),
        username: username.map(str::to_owned),
    };
    assert_eq!(
        names,
        vec![
            name(77, "Nick 77", Some("user77")),
            name(78, "Global 78", Some("user78")),
            name(79, "user79", Some("user79")),
            name(80, "Nick 80", None),
            name(big, "big", Some("big")),
        ],
        "nickname, then global name, then username in ID order; blank names \
         and usernames are skipped; nameless and unknown IDs are omitted"
    );
    // The same precedence names every full profile that has a stored name.
    assert_eq!(
        profiles
            .iter()
            .filter(|p| p.user_id != "81")
            .map(|p| (p.user_id.clone(), p.display_name.clone()))
            .collect::<Vec<_>>(),
        names
            .iter()
            .map(|n| (n.user_id.clone(), n.display_name.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        profiles
            .iter()
            .find(|p| p.user_id == "81")
            .unwrap()
            .display_name,
        "81"
    );

    assert!(
        remote
            .store
            .member_display_names(remote.scope.clone(), Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
    let too_many = (1..=DIRECTORY_PROFILE_LOOKUP_LIMIT as i64 + 1).collect();
    assert!(
        remote
            .store
            .member_display_names(remote.scope.clone(), too_many)
            .await
            .is_err(),
        "the lookup stays bounded"
    );
    assert!(
        remote
            .store
            .member_display_names(remote.scope.clone(), vec![0])
            .await
            .is_err()
    );
    d.close().await;
    assert!(
        is_tenant_err(
            &remote
                .store
                .member_display_names(remote.scope.clone(), Vec::new())
                .await
                .unwrap_err(),
            |e| matches!(e, TenantDataError::Membership)
        ),
        "empty reads must verify captured membership"
    );
}

#[tokio::test]
async fn pending_rejoin_receipt_created_on_first_insert_and_removed_on_erasure() {
    let d = Dir::init().await;
    d.join(77, Some(900), 1_500).await;
    assert!(
        d.store
            .has_pending_rejoin_note(d.scope.clone(), 77)
            .await
            .unwrap(),
        "first directory row must persist durable rejoin-note eligibility"
    );
    d.join(12, Some(500), 1_000).await;
    d.depart(12, 2_000).await;
    d.join(12, Some(2_500), 3_000).await;
    assert!(
        d.store
            .has_pending_rejoin_note(d.scope.clone(), 12)
            .await
            .unwrap()
    );
    d.close().await;
    assert!(d.store.erase_closed_scope(d.scope.clone()).await.unwrap());
    let pending: i64 = d
        .query_one("SELECT COUNT(*) FROM guild_member_pending_rejoin_notes WHERE guild_id=10")
        .await;
    assert_eq!(pending, 0);
}

#[tokio::test]
async fn current_rejoin_note_pairs_receipt_with_the_current_stay() {
    const USER: i64 = 10;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let d = Dir::with_probe(&probe).await;
    d.init(1_000).await;
    let read = || async {
        let (stay, pending) = d
            .store
            .current_rejoin_note(d.scope.clone(), USER)
            .await
            .unwrap();
        (stay, pending.unwrap())
    };
    assert_eq!(read().await, (None, false));

    d.join(USER, Some(1_000), 1_000).await;
    let (old_stay, pending) = read().await;
    let old_stay = old_stay.unwrap();
    assert!(pending);
    // A ban retains the stay and its receipt while taking the member off the roster.
    d.ban(USER, 1_500).await;
    assert_eq!(read().await, (None, false));
    d.depart(USER, 2_000).await;
    assert_eq!(read().await, (None, false));

    d.join(USER, Some(3_000), 3_000).await;
    let before = probe.transactions();
    let (current_stay, pending) = read().await;
    assert_eq!(probe.transactions() - before, 1);
    let current_stay = current_stay.unwrap();
    assert_ne!(current_stay, old_stay);
    assert!(pending);

    let receipt_scope = d.scope.clone();
    let receipt_stay = old_stay.clone();
    let changed = d
        .store
        .test_db()
        .with_conn(move |conn| {
            conn.execute_bounded(
                "UPDATE guild_member_pending_rejoin_notes SET stay_id=?4,joined_at_ms=1000
                 WHERE guild_id=?1 AND enrollment_id=?2 AND user_id=?3",
                params![
                    receipt_scope.guild_id(),
                    receipt_scope.enrollment().id.as_str(),
                    USER,
                    receipt_stay
                ],
                65_536,
            )
        })
        .await
        .unwrap();
    assert_eq!(changed, 1);
    assert_eq!(read().await, (Some(current_stay.clone()), false));

    d.store
        .clear_pending_rejoin_note(d.scope.clone(), USER, &old_stay)
        .await
        .unwrap();
    assert_eq!(read().await, (Some(current_stay), false));

    d.close().await;
    assert!(is_tenant_err(
        &d.store
            .current_rejoin_note(d.scope.clone(), USER)
            .await
            .unwrap_err(),
        |e| matches!(e, TenantDataError::Membership)
    ));
}

#[tokio::test]
async fn rejoin_receipt_timeout_reopens_a_verified_stay_snapshot() {
    const USER: i64 = 10;
    let d = Dir::init().await;
    d.join(USER, Some(1_000), 1_000).await;
    let expected_stay = d
        .store
        .current_member_stay_id(d.scope.clone(), USER)
        .await
        .unwrap()
        .unwrap();
    let (fixture, remote) = d.remote_sqlite().await;

    fixture.timeout_next_matching_cursor("guild_member_pending_rejoin_notes");
    let before = fixture.read_begins();
    let (stay, receipt) = remote
        .store
        .current_rejoin_note(remote.scope.clone(), USER)
        .await
        .unwrap();
    assert_eq!(stay.as_deref(), Some(expected_stay.as_str()));
    assert!(crate::db_compat::is_remote_interactive_timeout(
        &receipt.unwrap_err()
    ));
    assert_eq!(fixture.read_begins() - before, 2);
}

#[tokio::test]
async fn live_and_page_rejoins_use_new_stays_without_old_join_reuse() {
    let d = Dir::init().await;
    d.join(10, Some(500), 1_000).await;
    d.depart(10, 2_000).await;
    d.join(10, Some(2_500), 3_000).await;
    assert_eq!(d.member(10).await.joined_at_ms, Some(2_500));
    assert_eq!(
        d.stay_count(10).await,
        1,
        "ordinary prior stay must be purged on live rejoin"
    );
    assert!(
        d.store
            .has_pending_rejoin_note(d.scope.clone(), 10)
            .await
            .unwrap(),
        "live rejoin must persist a durable rejoin-note receipt"
    );
    let stale = d.join(10, Some(2_500), 3_500).await;
    assert!(
        !stale.membership_refresh,
        "stale gateway add must not rotate the stay again"
    );
    assert!(
        d.store
            .has_pending_rejoin_note(d.scope.clone(), 10)
            .await
            .unwrap(),
        "durable receipt must survive a stale gateway observation"
    );
    let stay = d
        .store
        .current_member_stay_id(d.scope.clone(), 10)
        .await
        .unwrap()
        .expect("rejoin must capture a current stay");
    d.store
        .clear_pending_rejoin_note(d.scope.clone(), 10, &stay)
        .await
        .unwrap();
    assert!(
        !d.store
            .has_pending_rejoin_note(d.scope.clone(), 10)
            .await
            .unwrap()
    );
    assert_eq!(
        d.depart(10, 4_000).await.unwrap().completed_stay_ms,
        Some(1_500)
    );
    d.join(10, None, 5_000).await;
    assert_eq!(
        d.member(10).await.joined_at_ms,
        None,
        "unknown new join must not inherit old stay date"
    );

    let claim = d.claim(5_001).await;
    let mut p = page(MemberSyncPhase::Members, None, false);
    p.members.push(observed(10, Some(5_500), 5_500));
    d.commit(claim, p, 5_501).await;
    assert_eq!(d.member(10).await.joined_at_ms, Some(5_500));
    let stay: i64 = d
        .query_one("SELECT joined_at_ms FROM guild_member_stays WHERE guild_id=10 AND user_id=10")
        .await;
    assert_eq!(stay, 5_500);
}

/// Rows a member page keeps for `user_id`: stays as (joined, ended_unknown),
/// rejoin note stay ids, and state observation kinds.
async fn member_history(
    store: &GuildDataStore,
    user_id: i64,
) -> (Vec<(Option<i64>, bool)>, Vec<String>, Vec<String>) {
    store
        .test_db()
        .with_conn(move |conn| {
            let mut stays = conn.prepare("SELECT joined_at_ms,ended_unknown FROM guild_member_stays WHERE guild_id=10 AND user_id=?1 ORDER BY joined_at_ms")?;
            let stays = stays
                .query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>>>()?;
            let mut notes = conn.prepare("SELECT stay_id FROM guild_member_pending_rejoin_notes WHERE guild_id=10 AND user_id=?1")?;
            let notes = notes
                .query_map(params![user_id], |r| Ok(r.get(0)?))?
                .collect::<Result<Vec<_>>>()?;
            let mut kinds = conn.prepare("SELECT kind FROM guild_member_state_observations WHERE guild_id=10 AND user_id=?1 ORDER BY observed_at_ms")?;
            let kinds = kinds
                .query_map(params![user_id], |r| Ok(r.get(0)?))?
                .collect::<Result<Vec<_>>>()?;
            Ok((stays, notes, kinds))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn member_page_rejoin_purges_the_prior_ordinary_history() {
    const USER: i64 = 30;
    let d = Dir::init().await;
    d.join(USER, Some(500), 1_000).await;
    d.depart(USER, 2_000).await;
    // Leftovers of the prior stay: a rejoin note and a state observation.
    d.store
        .test_db()
        .with_conn(|conn| {
            conn.execute_bounded("INSERT INTO guild_member_pending_rejoin_notes(guild_id,enrollment_id,user_id,stay_id,joined_at_ms) SELECT guild_id,enrollment_id,user_id,stay_id,joined_at_ms FROM guild_member_stays WHERE guild_id=10 AND user_id=?1", params![USER], 1 << 20)?;
            conn.execute_bounded(&format!("INSERT INTO guild_member_state_observations(guild_id,enrollment_id,observation_id,user_id,kind,observed_at_ms) VALUES(10,'{ENROLLMENT_A}','prior',?1,'membership_changed',2000)"), params![USER], 1 << 20)
        })
        .await
        .unwrap();
    let (stays, notes, kinds) = member_history(&d.store, USER).await;
    assert_eq!(stays, vec![(Some(500), false)]);
    assert_eq!((notes.len(), kinds.len()), (1, 1));

    let claim = d.claim(2_500).await;
    let mut p = page(MemberSyncPhase::Members, None, false);
    p.members.push(observed(USER, Some(2_600), 3_000));
    d.commit(claim, p, 3_000).await;
    let stay = d
        .store
        .current_member_stay_id(d.scope.clone(), USER)
        .await
        .unwrap()
        .expect("rejoin starts a stay");
    let (stays, notes, kinds) = member_history(&d.store, USER).await;
    assert_eq!(stays, vec![(Some(2_600), false)], "prior stay purged");
    assert_eq!(notes, vec![stay], "rejoin note names the new stay");
    assert!(kinds.is_empty(), "prior observations purged: {kinds:?}");
}

#[tokio::test]
async fn member_page_join_change_ends_a_ban_history_stay_as_unknown() {
    const USER: i64 = 31;
    let d = Dir::init().await;
    d.join(USER, Some(500), 1_000).await;
    d.ban(USER, 1_100).await;
    d.join(USER, Some(2_000), 2_100).await;
    let (stays, _, before) = member_history(&d.store, USER).await;
    assert_eq!(stays.last(), Some(&(Some(2_000), false)));

    let claim = d.claim(2_500).await;
    let mut p = page(MemberSyncPhase::Members, None, false);
    p.members.push(observed(USER, Some(3_000), 3_100));
    d.commit(claim, p, 3_100).await;
    let (after, _, kinds) = member_history(&d.store, USER).await;
    let mut expected = stays;
    *expected.last_mut().unwrap() = (Some(2_000), true);
    expected.push((Some(3_000), false));
    assert_eq!(after, expected, "the replaced stay ends as unknown");
    assert_eq!(&kinds[..before.len()], &before[..]);
    assert_eq!(&kinds[before.len()..], ["membership_changed"]);
}

/// Runs one page-batch write over `changed` in its own rolled-back write.
async fn run_batch_write(
    store: &GuildDataStore,
    sql: &'static str,
    changed: &serde_json::Value,
) -> Result<usize> {
    let data = changed.to_string();
    store
        .test_db()
        .with_conn(move |conn| {
            // Run alone, a write can break a foreign key that its batch order
            // keeps (notes go before their stays), so foreign keys are off for
            // this one rolled-back write. Other constraints still apply.
            conn.execute_batch("PRAGMA foreign_keys=OFF")?;
            let changed = (|| {
                let tx = conn.transaction_immediate()?;
                let params = params![10, ENROLLMENT_A, data];
                tx.execute_bounded(sql, params, 64 << 20)
            })();
            conn.execute_batch("PRAGMA foreign_keys=ON")?;
            changed
        })
        .await
}

#[tokio::test]
async fn member_batch_write_filters_match_their_skip_predicates() {
    use super::super::member_directory::{MEMBER_BATCH_WRITES, MemberBatchRows};
    const USER: i64 = 40;
    let d = Dir::init().await;
    d.join(USER, None, 1_000).await;
    let stay = d
        .store
        .current_member_stay_id(d.scope.clone(), USER)
        .await
        .unwrap()
        .unwrap();
    // State every gated write acts on: the join left an open stay without a
    // join time and a rejoin note; add a state observation.
    d.exec_batch(&format!(
        "INSERT INTO guild_member_state_observations(guild_id,enrollment_id,observation_id,user_id,kind,observed_at_ms) VALUES(10,'{ENROLLMENT_A}','prior',{USER},'membership_changed',900)"
    ))
    .await;
    // A changed member that selects every gated write.
    let selecting = serde_json::json!({
        "id": USER, "username": "user", "global_name": null, "nickname": null,
        "search_text": "user", "is_current": true, "joined_at_ms": 500,
        "current_stay_id": stay, "observed_at_ms": 2_000, "revision": 1,
        "clear_ban": true, "new_stay_id": "new-stay", "new_stay_joined_at_ms": 500,
        "new_stay_provenance": "imported", "pending_rejoin": true,
        "purge_prior": true, "old_stay_id": stay,
        "unknown_observation_id": "new-observation", "fill_stay_id": stay,
        "fill_joined_at_ms": 500,
    });
    for (rows, _, sql) in MEMBER_BATCH_WRITES {
        let (field, filter) = match rows {
            MemberBatchRows::All => {
                assert!(sql.contains("FROM json_each(?3) WHERE true"), "{sql}");
                continue;
            }
            MemberBatchRows::Flagged(field) => (field, "=1"),
            MemberBatchRows::Present(field) => (field, " IS NOT NULL"),
        };
        let set = selecting[field].clone();
        let filter = format!("FROM json_each(?3) WHERE json_extract(value,'$.{field}'){filter}");
        assert!(sql.contains(&filter), "{field}: {sql}");
        let unset = if set == true {
            serde_json::json!(false)
        } else {
            serde_json::Value::Null
        };
        for value in [Some(set), Some(unset), None] {
            let mut member = selecting.clone();
            match &value {
                Some(value) => member[field] = value.clone(),
                None => drop(member.as_object_mut().unwrap().remove(field)),
            }
            let changed = serde_json::json!([member]);
            let selected = rows.selects(changed.as_array().unwrap());
            let result = run_batch_write(&d.store, sql, &changed).await;
            // A write the predicate skips must change nothing; a write it
            // selects must change rows of this state.
            match (selected, result) {
                (false, Ok(0)) | (true, Ok(1..)) => {}
                (selected, other) => {
                    panic!("{field}={value:?} selected={selected}: {other:?}: {sql}")
                }
            }
        }
    }
}

#[tokio::test]
async fn changed_join_and_delayed_leave_preserve_new_stay() {
    let d = Dir::init().await;
    d.join(11, Some(500), 1_000).await;
    d.ban(11, 1_100).await;
    d.join(11, Some(3_000), 3_100).await;
    assert!(matches!(
        d.depart_checked(11, 3_200, Some(500)).await,
        MemberDepartureDecision::NeedsVerification
    ));
    assert!(d.member(11).await.is_current);
    let ban_check = d.next_check(3_200).await.unwrap();
    assert_eq!(ban_check.kind, MemberVerifyKind::Ban);
    d.store
        .defer_member_target_check(d.scope.clone(), ban_check, 10_000)
        .await
        .unwrap();
    let check = d.next_check(3_200).await.unwrap();
    assert_eq!(check.kind, MemberVerifyKind::Member);
    d.settle_member_check(&check, Some(observed(11, Some(3_000), 3_300)), 3_300)
        .await;
    let (stays, _, _) = member_history(&d.store, 11).await;
    assert_eq!(stays, vec![(Some(500), true), (Some(3_000), false)]);
    assert!(matches!(
        d.depart_checked(11, 4_000, Some(3_000)).await,
        MemberDepartureDecision::Applied(Some(_))
    ));
}

#[tokio::test]
async fn missing_cache_departure_uses_saved_join_and_positive_update_starts_new_stay() {
    let d = Dir::init().await;
    d.join(21, Some(500), 1_000).await;
    d.ban(21, 1_100).await;

    let MemberDepartureDecision::Applied(Some(departure)) = d.depart_checked(21, 2_000, None).await
    else {
        panic!("saved current stay should be applied without a Gateway cache token");
    };
    assert_eq!(departure.joined_at_ms, Some(500));
    assert_eq!(departure.completed_stay_ms, Some(1_500));

    let mut update = observed(21, Some(2_500), 3_000);
    update.is_join = false;
    d.observe(update).await;
    let member = d.member(21).await;
    assert!(
        member.is_current && member.joined_at_ms == Some(2_500) && member.departed_at_ms.is_none()
    );
    let stays = d
        .store
        .test_db()
        .with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT joined_at_ms,departed_at_ms FROM guild_member_stays WHERE guild_id=10 AND user_id=21 ORDER BY joined_at_ms")?;
            let rows = stmt.query_map((), |r| Ok((r.get::<Option<i64>>(0)?, r.get::<Option<i64>>(1)?)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
        })
        .await
        .unwrap();
    assert_eq!(stays, vec![(Some(500), Some(2_000)), (Some(2_500), None)]);
}

#[tokio::test]
async fn stale_or_ambiguous_member_updates_preserve_stay_and_queue_check() {
    let d = Dir::init().await;

    // 1) Absent member receiving a tokenless non-join update queues a member check.
    d.join(22, Some(500), 1_000).await;
    d.depart(22, 2_000).await;
    d.observe(MemberObservation {
        is_join: false,
        ..observed(22, None, 3_000)
    })
    .await;
    assert!(!d.member(22).await.is_current);
    let check = d.next_check(3_000).await.unwrap();
    assert_eq!((check.user_id, check.kind), (22, MemberVerifyKind::Member));
    d.settle_member_check(&check, None, 3_001).await;

    // 2) Delayed old-join update cannot resurrect a departed banned member.
    d.join(23, Some(500), 1_000).await;
    d.ban(23, 1_100).await;
    d.depart(23, 2_000).await;
    d.observe(MemberObservation {
        is_join: false,
        username: Some(Some("new display".into())),
        ..observed(23, Some(500), 3_000)
    })
    .await;
    let member = d.member(23).await;
    assert!(!member.is_current);
    assert_eq!(
        (member.joined_at_ms, member.departed_at_ms),
        (Some(500), Some(2_000))
    );
    let check = d.next_check(3_000).await.unwrap();
    assert_eq!((check.user_id, check.revision), (23, member.revision));
    assert_eq!(d.stay_count(23).await, 1);
    d.settle_member_check(&check, None, 3_001).await;

    // 3) Older join token cannot replace a current newer stay.
    d.join(24, Some(3_000), 3_100).await;
    d.observe(MemberObservation {
        is_join: false,
        username: Some(Some("updated display".into())),
        ..observed(24, Some(500), 3_200)
    })
    .await;
    let member = d.member(24).await;
    assert!(member.is_current && member.joined_at_ms == Some(3_000));
    let check = d.next_check(3_200).await.unwrap();
    assert_eq!((check.user_id, check.revision), (24, member.revision));
    assert_eq!(d.stay_count(24).await, 1);
    d.settle_member_check(&check, Some(observed(24, Some(3_000), 3_201)), 3_201)
        .await;

    // 4) Positive non-join update after departure queues check at current revision.
    d.join(87, Some(500), 1_000).await;
    d.depart(87, 2_000).await;
    d.observe(MemberObservation {
        is_join: false,
        ..observed(87, Some(500), 3_000)
    })
    .await;
    let check = d.next_check(3_000).await.unwrap();
    assert_eq!(check.user_id, 87);
    assert_eq!(check.reason, "positive_update_join_uncertain");
    assert_eq!(check.revision, d.member(87).await.revision);
}

#[tokio::test]
async fn member_total_is_exact_after_terminal_page_and_survives_later_stages() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    let mut first = page(MemberSyncPhase::Members, None, false);
    first.members = vec![
        observed(31, Some(500), 1_000),
        observed(32, Some(500), 1_000),
    ];
    first.total_estimate = Some(999);
    first.next_cursor = Some("32".into());
    let queued = d.commit(claim, first, 1_001).await;
    assert_eq!(queued.total_estimate, Some(999));
    assert!(queued.total_is_estimated);

    let claim = d.claim(16_001).await;
    let mut terminal = page(MemberSyncPhase::Members, claim.cursor.clone(), true);
    terminal.members = vec![observed(33, Some(500), 16_001)];
    terminal.total_estimate = Some(999);
    let after_members = d.commit(claim, terminal, 16_002).await;
    assert_eq!(after_members.phase.as_deref(), Some("bans"));
    assert_eq!(after_members.total_estimate, Some(3));
    assert!(!after_members.total_is_estimated);

    let claim = d.claim(31_002).await;
    let mut bans = page(MemberSyncPhase::Bans, claim.cursor.clone(), true);
    bans.total_estimate = Some(1_000);
    let after_bans = d.commit(claim, bans, 31_003).await;
    assert_eq!(after_bans.total_estimate, Some(3));
    assert!(!after_bans.total_is_estimated);
}

#[tokio::test]
async fn queued_eta_is_anchored_then_becomes_unknown_without_progress() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    let mut first = page(MemberSyncPhase::Members, None, false);
    first.members = vec![observed(41, Some(500), 1_000)];
    first.next_cursor = Some("41".into());
    first.total_estimate = Some(100);
    first.page_size = 10;
    first.active_guild_count = 3;
    let first_status = d.commit(claim, first, 1_001).await;
    assert_eq!(first_status.status, "queued");
    let finish = first_status.phase_finish_at.unwrap();
    // Ten remaining data pages and a terminal request share the 15s pace
    // across three active guilds after the next request becomes due.
    assert_eq!(finish, 16_001 + 11 * 45_000);
    let later = d.status(10_001).await;
    assert_eq!(later.phase_finish_at, Some(finish));
    assert!(later.phase_remaining_seconds.unwrap() < first_status.phase_remaining_seconds.unwrap());
    let stale = d.status(121_002).await;
    assert_eq!(stale.status, "queued");
    assert_eq!(
        (stale.phase_finish_at, stale.phase_remaining_seconds),
        (None, None)
    );
    assert_eq!(stale.estimate_reason.as_deref(), Some("worker_unconfirmed"));
    let claim = d.claim(121_002).await;
    d.defer(claim, "rate_limited", 200_000, 121_003).await;
    let waiting = d.status(121_003).await;
    assert_eq!(waiting.status, "waiting");
    assert_eq!(waiting.status_reason.as_deref(), Some("rate_limited"));
    assert_eq!(waiting.next_attempt_at, Some(200_000));
    assert_eq!(waiting.phase_finish_at, None);
    assert_eq!(waiting.estimate_reason.as_deref(), Some("rate_limited"));
}

#[tokio::test]
async fn revision_stale_page_can_release_only_its_claim_at_normal_pace() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    d.join(51, Some(500), 1_001).await;
    let stale = d
        .try_commit(
            claim.clone(),
            page(MemberSyncPhase::Members, None, false),
            1_002,
        )
        .await;
    assert!(is_sync_err(&stale.unwrap_err(), |e| matches!(
        e,
        MemberSyncError::Stale
    )));
    d.defer(claim.clone(), "directory_changed", 16_002, 1_002)
        .await;
    assert!(d.try_claim(16_001).await.is_none());
    let retry = d.claim(16_002).await;
    assert_eq!(
        (&retry.cursor, &retry.run_id),
        (&claim.cursor, &claim.run_id)
    );
    assert!(retry.generation > claim.generation);
    assert!(
        d.store
            .defer_member_sync(d.scope.clone(), claim, "late".into(), 31_002, 16_003)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn verified_absence_has_unknown_event_time_and_gap_cleanup_is_targeted() {
    let d = Dir::completed_backfilled().await;
    d.join(12, Some(500), 1_000).await;
    d.ban(12, 1_500).await;
    d.queue_check(12, MemberVerifyKind::Member, "missed_event", 2_000)
        .await;
    let check = d.next_check(2_000).await.unwrap();
    d.settle_member_check(&check, None, 2_100).await;
    let history = d.history(12, 50).await;
    let missing = history
        .entries
        .iter()
        .find(|e| e.kind == "member_state_observation")
        .unwrap();
    assert_eq!(
        (missing.occurred_at_ms, missing.observed_at_ms),
        (None, Some(1_500))
    );
    assert!(missing.case_id.is_none());
    let first = d.history(12, 1).await;
    assert_eq!(first.entries[0].kind, "member_state_observation");
    let second = d
        .store
        .member_history(d.scope.clone(), 12, first.next_cursor, 1)
        .await
        .unwrap();
    assert_eq!(
        second.entries[0].kind, "join",
        "unknown event time paginates by verification time without inventing a dated departure"
    );
    assert!(d.stay_ended_unknown(12).await);
    let MemberDepartureDecision::Applied(Some(departed)) = d.depart_checked(12, 2_200, None).await
    else {
        panic!("a later matching remove should close the pending stay");
    };
    assert_eq!(
        (
            departed.user_id,
            departed.joined_at_ms,
            departed.departed_at_ms,
            departed.completed_stay_ms
        ),
        (12, Some(500), 2_200, Some(1_700))
    );
    let stay: (Option<i64>, bool) = d
        .store
        .test_db()
        .with_conn(|conn| {
            conn.query_row(
                "SELECT departed_at_ms,ended_unknown FROM guild_member_stays WHERE guild_id=10 AND user_id=12",
                (),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!(stay, (Some(2_200), false));
    d.ban(13, 2_200).await;
    d.queue_check(13, MemberVerifyKind::Ban, "missed_event", 2_300)
        .await;
    let ban_check = d.next_check(2_300).await.unwrap();
    d.settle_ban_check(&ban_check, false, 2_400).await;
    let ban_history = d.history(13, 50).await;
    assert!(ban_history.entries.iter().any(|e| {
        e.kind == "ban_absent_state_observation"
            && e.occurred_at_ms.is_none()
            && e.observed_at_ms == Some(2_400)
    }));
    assert!(!d.member(13).await.is_banned);

    d.join(14, Some(500), 2_500).await;
    d.depart(14, 3_000).await;
    d.mark_observed_gap("gateway_gap", 3_100).await;
    assert!(d.next_cleanup(400_000).await.is_none());
    for (claim_at, committed_at) in [(3_100, 3_101), (18_101, 18_102)] {
        let claim = d.claim_audit(claim_at).await;
        d.commit_audit(claim, vec![], None, true, committed_at)
            .await;
    }
    assert!(
        d.next_cleanup(400_000).await.is_none(),
        "after audit recovery, gap cleanup first queues a member presence check"
    );
    let check = d.next_check(400_000).await.unwrap();
    assert_eq!(check.user_id, 14);
    d.settle_member_check(&check, None, 400_001).await;
    let candidate = d.next_cleanup(400_001).await.unwrap();
    d.settle_cleanup(candidate, false, 400_002).await;
    assert!(d.try_member(14).await.is_none());
}

#[tokio::test]
async fn stalled_pagination_needs_attention_and_stale_controls_do_not_overwrite_it() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    d.defer(claim, "pagination_stalled", 2_000, 1_001).await;
    let stalled = d.status(2_000).await;
    assert_eq!(stalled.status, "needs_attention");
    assert_eq!(stalled.status_reason.as_deref(), Some("pagination_stalled"));
    assert!(d.try_claim(3_000).await.is_none());
    let error = d
        .try_action(MemberSyncAction::Pause, "stale-pause", 3_100)
        .await
        .unwrap_err();
    assert!(is_sync_err(&error, |e| matches!(
        e,
        MemberSyncError::Invalid
    )));
    assert_eq!(d.status(3_100).await.status, "needs_attention");
    d.action(MemberSyncAction::Retry, "retry-stall", 3_200)
        .await;
    assert!(d.try_claim(3_200).await.is_some());
}

async fn seed_stalled_audit_recovery(d: &Bound) {
    d.init(5_000).await;
    d.member_write(&[
        "UPDATE guild_member_seed SET initial_completed_at_ms=5000 WHERE guild_id=10",
        "UPDATE guild_member_sync SET phase='complete',status='complete',completed_at_ms=5000,last_success_at_ms=5000 WHERE guild_id=10",
        "INSERT INTO guild_member_audit_recovery(guild_id,enrollment_id,bot_id,run_id,started_at_ms,status,status_reason,generation,processed)
         VALUES(10,(SELECT enrollment_id FROM guild_member_seed WHERE guild_id=10 LIMIT 1),42,'audit-run',5000,'needs_attention','pagination_stalled',0,0)
         ON CONFLICT(guild_id) DO UPDATE SET status='needs_attention',status_reason='pagination_stalled',lease_owner=NULL,lease_until_ms=NULL",
    ])
    .await;
}

#[tokio::test]
async fn retry_requeues_audit_pagination_stall_after_initial_complete() {
    let d = Dir::ready().await;
    seed_stalled_audit_recovery(&d).await;
    assert!(!d.status(5_500).await.audit_recovery_pending);
    d.action(MemberSyncAction::Retry, "retry-audit-stall", 6_000)
        .await;
    let status = d.status(6_000).await;
    assert_eq!(status.status, "complete");
    assert_eq!(status.audit_recovery_status.as_deref(), Some("queued"));
    assert_eq!(status.audit_recovery_reason, None);
    assert!(status.audit_recovery_next_attempt_at.unwrap_or(0) >= 6_000);
}

#[tokio::test]
async fn retry_does_not_resume_paused_reconciliation_for_stalled_audit() {
    let d = Dir::ready().await;
    seed_stalled_audit_recovery(&d).await;
    d.action(MemberSyncAction::Reconcile, "reconcile", 6_000)
        .await;
    d.action(MemberSyncAction::Pause, "pause", 6_001).await;
    let before = d.status(6_002).await;
    assert_eq!(before.status, "paused");
    assert!(!before.allows_member_sync_retry());
    let error = d
        .try_action(MemberSyncAction::Retry, "retry", 6_003)
        .await
        .unwrap_err();
    assert!(is_sync_err(&error, |e| matches!(
        e,
        MemberSyncError::Invalid
    )));
    let after = d.status(6_003).await;
    assert_eq!(after.status, "paused");
    assert_eq!(
        after.audit_recovery_status.as_deref(),
        Some("needs_attention")
    );
    assert_eq!(after.progress_revision, before.progress_revision);
}

#[tokio::test]
async fn control_status_failure_rolls_back_instead_of_reporting_committed_failure() {
    let d = Dir::init().await;
    // A trigger changes the bot identity after the control update, so the
    // subsequent status projection fails. The control must roll back with it.
    d.exec_batch(
        "CREATE TRIGGER bad_pause_status AFTER UPDATE OF status ON guild_member_sync WHEN NEW.status='paused' BEGIN UPDATE guild_member_seed SET bot_id=999 WHERE guild_id=NEW.guild_id; END;",
    )
    .await;
    assert!(
        d.try_action(MemberSyncAction::Pause, "pause", 1_100)
            .await
            .is_err()
    );
    let (state, bot_id): (String, i64) = d
        .store
        .test_db()
        .with_conn(|conn| {
            conn.query_row(
                "SELECT s.status,seed.bot_id FROM guild_member_sync s JOIN guild_member_seed seed USING(guild_id) WHERE s.guild_id=10",
                (),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await
        .unwrap();
    assert_eq!((state.as_str(), bot_id), ("queued", 42));
}

#[tokio::test]
async fn retry_accepts_expired_running_lease_and_fences_old_worker() {
    let d = Dir::init().await;
    let old_claim = d
        .store
        .claim_member_sync(d.scope.clone(), 42, "old-worker".into(), 1_000, 90_000)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(d.status(91_000).await.status, "running");
    let error = d
        .try_action(MemberSyncAction::Retry, "active-lease", 91_000)
        .await
        .unwrap_err();
    assert!(is_sync_err(&error, |e| matches!(
        e,
        MemberSyncError::Invalid
    )));

    let expired = d.status(91_001).await;
    assert_eq!(expired.status, "waiting");
    assert!(expired.allows_member_sync_retry());
    assert_eq!(
        d.action(MemberSyncAction::Retry, "expired-lease", 91_001)
            .await
            .status,
        "queued"
    );

    let error = d
        .store
        .defer_member_sync(
            d.scope.clone(),
            old_claim,
            "transient".into(),
            92_000,
            91_001,
        )
        .await
        .unwrap_err();
    assert!(is_sync_err(&error, |e| matches!(e, MemberSyncError::Stale)));
    assert!(
        d.store
            .claim_member_sync(d.scope.clone(), 42, "new-worker".into(), 91_001, 90_000)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn foreign_audit_recovery_commit_survives_modest_capacity_headroom() {
    let d = Dir::completed().await;
    d.mark_observed_gap("gateway_gap", 6_000).await;
    d.store
        .test_db()
        .with_conn(|conn| {
            let allocated = crate::capacity::sample(conn)?.allocated_bytes;
            conn.set_test_capacity_limits(
                allocated + 72 * 1024 * 1024,
                allocated + 96 * 1024 * 1024,
            );
            Ok(())
        })
        .await
        .unwrap();
    let claim = d.claim_audit(6_000).await;
    let audit = audit_snap(
        8_001,
        55,
        Some(99),
        MemberAuditAction::Ban,
        5_500,
        Some("foreign moderator"),
    );
    d.commit_audit(claim, vec![audit], None, true, 6_001).await;
    let case = d
        .store
        .case_for_source(
            d.scope.clone(),
            CaseSource::DiscordAudit { entry_id: 8_001 },
        )
        .await
        .unwrap()
        .expect("foreign audit must materialize a guild case");
    assert!(!case.removed);
    let indexed: i64 = d
        .query_one("SELECT COUNT(*) FROM guild_member_case_index WHERE guild_id=10 AND user_id=55")
        .await;
    assert_eq!(indexed, 1, "trigger must index the recovered case");
}

#[tokio::test]
async fn retry_clears_only_permission_deadline_and_audit_only_keeps_completion() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    d.defer(claim, "permission_denied", 3_601_000, 1_001).await;
    d.action(MemberSyncAction::Retry, "retry-once", 2_000).await;
    assert!(d.try_claim(2_000).await.is_some());
    d.mark_complete(5_000, false).await;
    d.mark_observed_gap("gateway_gap", 6_000).await;
    let status = d.status(6_000).await;
    assert_eq!(status.initial_completed_at, Some(5_000));
    assert!(status.audit_recovery_pending);
    let ban = d.claim_audit(6_000).await;
    assert_eq!(ban.cursor, None);
    d.commit_audit(ban, vec![], None, true, 6_001).await;
    let unban = d.claim_audit(21_001).await;
    assert_eq!(unban.cursor.as_deref(), Some("unban:"));
    d.mark_observed_gap("another_gateway_gap", 21_001).await;
    d.commit_audit(unban, vec![], None, true, 21_002).await;
    let followup = d.claim_audit(36_002).await;
    assert_eq!(
        followup.cursor, None,
        "gap after first cursor must restart at newest audit entries"
    );
    d.commit_audit(followup, vec![], None, true, 36_003).await;
    let followup_unban = d.claim_audit(51_003).await;
    d.commit_audit(followup_unban, vec![], None, true, 51_004)
        .await;
    let done = d.status(51_004).await;
    assert_eq!(done.initial_completed_at, Some(5_000));
    assert_eq!(done.audit_recovery_status.as_deref(), Some("complete"));
    assert_eq!(done.status, "complete");
}

#[tokio::test]
async fn previously_banned_excludes_current_and_pending_success_respects_newer_unban() {
    let d = Dir::completed().await;
    d.ban(20, 2_000).await;
    d.ban(21, 2_000).await;
    d.unban(21, 3_000).await;
    let previous = d.search(None, MemberStatusFilter::PreviouslyBanned).await;
    assert_eq!(
        previous
            .members
            .iter()
            .map(|m| m.user_id.as_str())
            .collect::<Vec<_>>(),
        vec!["21"]
    );
    let op = ENROLLMENT_B.to_string();
    d.store
        .begin_member_ban_attempt(d.scope.clone(), 21, op.clone(), 4_000)
        .await
        .unwrap();
    assert!(
        d.unban(21, 4_100).await,
        "same-state delivery is an unresolved observation"
    );
    d.store
        .finish_member_ban_attempt(d.scope.clone(), 21, &op, CaseOutcome::Succeeded, 4_200)
        .await
        .unwrap();
    assert!(
        !d.member(21).await.is_banned,
        "later observed unban wins current-state fence"
    );
    assert_eq!(
        d.next_check(4_200).await.unwrap().kind,
        MemberVerifyKind::Ban
    );
}

#[tokio::test]
async fn no_row_remove_fences_inflight_page_and_old_join_cannot_reappear() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    assert!(matches!(
        d.depart_checked(61, 1_001, None).await,
        MemberDepartureDecision::Applied(None)
    ));
    let mut old_page = page(MemberSyncPhase::Members, None, false);
    old_page.members = vec![observed(61, Some(500), 1_000)];
    old_page.next_cursor = Some("61".into());
    assert!(is_sync_err(
        &d.try_commit(claim.clone(), old_page, 1_002)
            .await
            .unwrap_err(),
        |e| matches!(e, MemberSyncError::Stale)
    ));
    d.defer(claim, "directory_changed", 16_002, 1_002).await;
    let retry = d.claim(16_002).await;
    let mut repeated = page(MemberSyncPhase::Members, None, false);
    repeated.members = vec![observed(61, Some(500), 16_002)];
    repeated.next_cursor = Some("61".into());
    d.commit(retry, repeated, 16_003).await;
    let member = d.member(61).await;
    assert!(!member.is_current && member.departed_at_ms == Some(1_001));
    assert_eq!(d.next_check(16_003).await.unwrap().user_id, 61);
}

#[tokio::test]
async fn older_member_page_token_preserves_live_newer_stay() {
    let d = Dir::init().await;
    d.join(62, Some(3_000), 3_100).await;
    let claim = d.claim(5_000).await;
    let mut stale = page(MemberSyncPhase::Members, None, false);
    stale.members = vec![observed(62, Some(500), 5_000)];
    stale.next_cursor = Some("62".into());
    d.commit(claim, stale, 5_001).await;
    let member = d.member(62).await;
    assert!(member.is_current && member.joined_at_ms == Some(3_000));
    let check = d.next_check(5_001).await.unwrap();
    assert_eq!((check.user_id, check.revision), (62, member.revision));
}

#[tokio::test]
async fn confirmed_ban_page_closes_open_stay_without_leave_time() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    let mut members = page(MemberSyncPhase::Members, None, true);
    members.members = vec![observed(63, Some(500), 1_000)];
    d.commit(claim, members, 1_001).await;
    let claim = d.claim(16_001).await;
    let mut bans = page(MemberSyncPhase::Bans, None, true);
    bans.bans = vec![ban_snap(63, None, Some("confirmed"))];
    d.commit(claim, bans, 16_002).await;
    let member = d.member(63).await;
    assert!(member.is_banned && member.ever_banned && !member.is_current);
    assert_eq!(
        (member.joined_at_ms, member.departed_at_ms),
        (Some(500), None)
    );
    assert!(d.stay_ended_unknown(63).await);
    let departed = d.depart(63, 17_000).await.unwrap();
    assert_eq!(
        (departed.joined_at_ms, departed.completed_stay_ms),
        (Some(500), Some(16_500))
    );
    assert_eq!(d.member(63).await.departed_at_ms, Some(17_000));
    assert!(!d.stay_ended_unknown(63).await);
}

#[tokio::test]
async fn remove_before_confirmed_ban_keeps_saved_departure() {
    let d = Dir::init().await;
    d.join(66, Some(500), 1_000).await;
    assert_eq!(
        d.depart(66, 2_000).await.unwrap().completed_stay_ms,
        Some(1_500)
    );
    assert!(d.ban(66, 2_100).await);
    let profile = d.member(66).await;
    assert!(!profile.is_current && profile.is_banned && profile.ever_banned);
    assert_eq!(profile.departed_at_ms, Some(2_000));
    assert!(d.depart(66, 2_200).await.is_none());
}

#[tokio::test]
async fn known_count_has_fixed_preliminary_eta_only_during_recent_queued_initialization() {
    let d = Dir::ready().await;
    assert_eq!(d.init(1_000).await.phase_finish_at, None);
    d.set_estimate(200, 100, 3, 1_001).await;
    let first = d.status(1_001).await;
    let finish = first.phase_finish_at.unwrap();
    assert_eq!(
        first.estimate_reason.as_deref(),
        Some("preliminary member-stage estimate; later stages have unknown totals")
    );
    let later = d.status(10_001).await;
    assert_eq!(later.phase_finish_at, Some(finish));
    assert!(later.phase_remaining_seconds.unwrap() < first.phase_remaining_seconds.unwrap());
    let stale = d.status(121_002).await;
    assert_eq!(stale.phase_finish_at, None);
    assert_eq!(stale.estimate_reason.as_deref(), Some("worker_unconfirmed"));
}

fn member_verification(
    check: &MemberTargetCheck,
    member: Option<MemberObservation>,
) -> MemberVerification {
    MemberVerification {
        user_id: check.user_id,
        revision: check.revision,
        kind: MemberVerifyKind::Member,
        present: member.is_some(),
        member,
        ban: None,
    }
}

#[tokio::test]
async fn tokenless_second_stay_leave_verifies_absence_then_returns_saved_duration_after_reopen() {
    for (replace_revision, remove_time) in [(true, 2_000), (false, 2_050), (false, 2_000)] {
        let d = Dir::init().await;
        d.join(64, Some(500), 1_000).await;
        d.depart(64, 1_100).await;
        d.join(64, Some(1_500), 1_600).await;
        assert!(matches!(
            d.depart_checked(64, 2_000, None).await,
            MemberDepartureDecision::NeedsVerification
        ));
        let old = d.next_check(2_000).await.unwrap();
        if replace_revision {
            d.observe(MemberObservation {
                username: Some(Some("changed profile".into())),
                ..observed(64, Some(1_500), 2_000)
            })
            .await;
        }
        assert!(matches!(
            d.depart_checked(64, remove_time, None).await,
            MemberDepartureDecision::NeedsVerification
        ));
        let verification = member_verification(&old, Some(observed(64, Some(1_500), 2_020)));
        let err = d
            .store
            .settle_member_target_check(d.scope.clone(), old.clone(), verification, 2_100)
            .await
            .unwrap_err();
        assert!(is_sync_err(&err, |e| matches!(e, MemberSyncError::Stale)));
        let reopened = d.reopen();
        let check = reopened.next_check(2_000).await.unwrap();
        assert_eq!(check.reason, "ambiguous_departure");
        assert!(check.expected_stay_id.is_some());
        assert_eq!(check.expected_stay_id, old.expected_stay_id);
        assert_eq!(check.requested_at_ms, 2_000);
        let departure = reopened
            .settle_member_check(&check, None, 2_100)
            .await
            .unwrap();
        assert_eq!(
            (
                departure.joined_at_ms,
                departure.departed_at_ms,
                departure.completed_stay_ms
            ),
            (Some(1_500), 2_000, Some(500))
        );
        assert!(!reopened.member(64).await.is_current);
        assert!(reopened.next_check(2_100).await.is_none());
    }
}

#[tokio::test]
async fn tokenless_second_stay_leave_preserves_present_or_newer_stay_without_orphan_check() {
    let d = Dir::init().await;
    d.join(65, Some(500), 1_000).await;
    d.depart(65, 1_100).await;
    d.join(65, Some(1_500), 1_600).await;
    assert!(matches!(
        d.depart_checked(65, 2_000, None).await,
        MemberDepartureDecision::NeedsVerification
    ));
    let check = d.next_check(2_000).await.unwrap();
    assert!(
        d.settle_member_check(&check, Some(observed(65, Some(1_500), 2_100)), 2_100)
            .await
            .is_none()
    );
    assert!(d.member(65).await.is_current);
    assert!(d.next_check(2_100).await.is_none());

    assert!(matches!(
        d.depart_checked(65, 2_200, None).await,
        MemberDepartureDecision::NeedsVerification
    ));
    let stale = d.next_check(2_200).await.unwrap();
    d.join(65, Some(3_000), 3_100).await;
    assert!(d.settle_member_check(&stale, None, 3_200).await.is_none());
    assert_eq!(d.member(65).await.joined_at_ms, Some(3_000));
    assert!(d.next_check(3_200).await.is_none());
}

#[tokio::test]
async fn retained_short_second_stay_confirms_ban_then_saved_departure() {
    let d = Dir::init().await;
    d.join(67, Some(500), 1_000).await;
    d.ban(67, 1_100).await;
    assert_eq!(
        d.depart(67, 1_200).await.unwrap().completed_stay_ms,
        Some(700)
    );
    d.unban(67, 1_300).await;
    d.join(67, Some(1_500), 1_600).await;
    d.ban(67, 1_700).await;
    let before = d.member(67).await;
    assert!(!before.is_current && before.is_banned && before.departed_at_ms.is_none());
    assert!(matches!(
        d.depart_checked(67, 1_800, None).await,
        MemberDepartureDecision::NeedsVerification
    ));
    let check = d.next_check(1_800).await.unwrap();
    assert_eq!(check.reason, "ambiguous_departure");
    let second = d.settle_member_check(&check, None, 1_900).await.unwrap();
    assert_eq!(
        (
            second.joined_at_ms,
            second.departed_at_ms,
            second.completed_stay_ms
        ),
        (Some(1_500), 1_800, Some(300))
    );
    let after = d.member(67).await;
    assert!(!after.is_current && after.is_banned && after.ever_banned);
    assert_eq!(after.departed_at_ms, Some(1_800));
}

#[tokio::test]
async fn case_projection_keeps_noop_and_ambiguous_app_unban_in_history_without_retention() {
    let d = Dir::init().await;
    d.record_app_case(CaseAction::Unban, CaseOutcome::Attempted, 71, 2_000, None)
        .await;
    d.record_app_case(CaseAction::Unban, CaseOutcome::Succeeded, 72, 2_000, None)
        .await;
    for id in [71, 72] {
        assert!(d.try_member(id).await.is_none());
        assert_eq!(d.history(id, 50).await.entries.len(), 1);
    }
    d.record_audit_case(79, CaseAction::Unban, 73, 2_000).await;
    assert!(d.member(73).await.ever_banned);
    d.record_app_case(CaseAction::Ban, CaseOutcome::Succeeded, 74, 2_000, None)
        .await;
    assert!(d.member(74).await.ever_banned);
}

#[tokio::test]
async fn eligible_first_status_and_missing_sync_job_fail_closed() {
    let d = Dir::ready().await;
    let first = d.status(1_000).await;
    assert_eq!(first.status, "queued");
    assert_eq!(first.run_kind.as_deref(), Some("initial"));
    assert_eq!(
        first.status_reason.as_deref(),
        Some("awaiting first bot initialization")
    );
    assert_eq!(first.run_id, None);
    let admitted = d.init(1_100).await;
    assert_eq!(admitted.status, "queued");
    assert!(admitted.run_id.is_some());
    assert_eq!(d.dashboard_status(1_100).await.run_id, admitted.run_id);

    d.member_write(&["DELETE FROM guild_member_sync WHERE guild_id=10"])
        .await;
    for (index, action) in [
        MemberSyncAction::Pause,
        MemberSyncAction::Resume,
        MemberSyncAction::Retry,
        MemberSyncAction::Reconcile,
    ]
    .into_iter()
    .enumerate()
    {
        let err = d
            .try_action(action, &format!("missing-{index}"), 1_150 + index as i64)
            .await
            .unwrap_err();
        assert!(is_sync_err(&err, |e| matches!(
            e,
            MemberSyncError::MissingJob
        )));
    }
    let corrupt = d.status(1_200).await;
    assert_eq!(
        (corrupt.status.as_str(), corrupt.run_id),
        ("needs_attention", None)
    );
    assert_eq!(d.init(1_300).await.status, "needs_attention");
}

#[tokio::test]
async fn dashboard_status_checks_stale_seed_and_legacy_bot_identity() {
    let d = Dir::init().await;
    let wrong_bot = d
        .store
        .member_sync_status(d.scope.clone(), 43, 1_001)
        .await
        .unwrap_err();
    assert!(is_sync_err(&wrong_bot, |e| matches!(
        e,
        MemberSyncError::BotIdentity
    )));

    // Model incompatible saved rows in the test store while keeping its
    // active membership intact so the checks exercise the status projection.
    let saved = libsql::Builder::new_local(d.f.store_path.clone())
        .build()
        .await
        .unwrap();
    let conn = saved.connect().unwrap();
    conn.execute_batch(&format!(
        "DROP TRIGGER guild_member_seed_identity;
         UPDATE guild_member_seed SET enrollment_id='{ENROLLMENT_B}' WHERE guild_id=10;"
    ))
    .await
    .unwrap();
    let stale_seed = d
        .store
        .member_sync_dashboard_status(d.scope.clone(), 1_001)
        .await
        .unwrap_err();
    assert!(is_tenant_err(&stale_seed, |e| matches!(
        e,
        TenantDataError::Membership
    )));

    conn.execute_batch("PRAGMA foreign_keys=OFF; DELETE FROM guild_member_seed WHERE guild_id=10;")
        .await
        .unwrap();
    let legacy = d.dashboard_status(1_001).await;
    assert_eq!(legacy.status, "needs_attention");
    assert_eq!(legacy.coverage, DirectoryCoverage::NotStarted);
    assert!(legacy.run_id.is_none());

    conn.execute_batch(
        "PRAGMA ignore_check_constraints=ON;
         UPDATE guild_member_sync SET bot_id=0 WHERE guild_id=10;",
    )
    .await
    .unwrap();
    let invalid_bot = d
        .store
        .member_sync_dashboard_status(d.scope.clone(), 1_001)
        .await
        .unwrap_err();
    assert!(is_sync_err(&invalid_bot, |e| matches!(
        e,
        MemberSyncError::Invalid
    )));
}

#[tokio::test]
async fn rejoin_clears_stale_current_ban_and_queues_ban_check() {
    let d = Dir::init().await;
    // Live rejoin clears stale ban and checks only the affected user.
    d.join(81, Some(500), 1_000).await;
    d.ban(81, 1_100).await;
    d.join(81, Some(1_500), 1_600).await;
    let profile = d.member(81).await;
    assert!(profile.is_current && !profile.is_banned && profile.ever_banned);
    let check = d.next_check(1_600).await.unwrap();
    assert_eq!((check.kind, check.user_id), (MemberVerifyKind::Ban, 81));
    d.settle_ban_check(&check, false, 1_700).await;
    assert!(d.member(81).await.is_current);
    assert!(d.next_check(1_700).await.is_none());

    // Member page rejoin clears stale ban and queues a ban check.
    d.ban(82, 1_750).await;
    let claim = d.claim(1_800).await;
    let mut members = page(MemberSyncPhase::Members, None, false);
    members.members = vec![observed(82, Some(1_900), 2_000)];
    members.next_cursor = Some("82".into());
    d.commit(claim, members, 2_001).await;
    let profile = d.member(82).await;
    assert!(profile.is_current && !profile.is_banned && profile.ever_banned);
    let check = d.next_check(2_001).await.unwrap();
    assert_eq!((check.kind, check.user_id), (MemberVerifyKind::Ban, 82));
}

#[tokio::test]
async fn old_stay_payload_cannot_replace_new_stay_name_or_search() {
    let d = Dir::init().await;
    d.observe(MemberObservation {
        username: Some(Some("Old Name".into())),
        ..observed(83, Some(500), 1_000)
    })
    .await;
    d.depart(83, 1_100).await;
    d.observe(MemberObservation {
        username: Some(Some("New Name".into())),
        ..observed(83, Some(1_500), 1_600)
    })
    .await;
    d.observe(MemberObservation {
        username: Some(Some("Old Alias".into())),
        ..observed(83, Some(500), 1_700)
    })
    .await;
    let profile = d.member(83).await;
    assert_eq!(profile.username.as_deref(), Some("New Name"));
    assert_eq!(profile.joined_at_ms, Some(1_500));
    assert_eq!(
        d.search(Some("new name"), MemberStatusFilter::Current)
            .await
            .members
            .len(),
        1
    );
    assert!(
        d.search(Some("old alias"), MemberStatusFilter::Current)
            .await
            .members
            .is_empty()
    );
}

#[tokio::test]
async fn known_rate_limit_has_retry_deadline_and_recent_anchored_finish() {
    let d = Dir::init().await;
    d.set_estimate(300, 100, 2, 1_001).await;
    let claim = d.claim(1_001).await;
    let mut first = page(MemberSyncPhase::Members, None, false);
    first.members = vec![observed(84, Some(500), 1_001)];
    first.next_cursor = Some("84".into());
    first.total_estimate = Some(300);
    first.active_guild_count = 2;
    d.commit(claim, first, 1_002).await;
    let claim = d.claim(16_002).await;
    d.defer(claim, "rate_limited", 50_000, 16_003).await;
    let waiting = d.status(16_003).await;
    assert_eq!(waiting.status, "waiting");
    assert_eq!(waiting.status_reason.as_deref(), Some("rate_limited"));
    assert_eq!(waiting.estimate_reason.as_deref(), Some("rate_limited"));
    assert_eq!(
        (
            waiting.next_attempt_at,
            waiting.last_progress_at,
            waiting.as_of
        ),
        (Some(50_000), Some(1_002), 16_003)
    );
    let finish = waiting.phase_finish_at.unwrap();
    assert!(finish > 50_000);
    assert_eq!(d.status(17_000).await.phase_finish_at, Some(finish));
    assert_eq!(d.status(200_000).await.phase_finish_at, None);
}

#[tokio::test]
async fn stalled_initial_import_checks_departures_then_preserves_stays_until_history_is_ready() {
    let d = Dir::init().await;
    for user_id in [85, 86] {
        d.join(user_id, Some(500), 1_000).await;
        d.depart(user_id, 1_100).await;
    }
    assert!(d.next_cleanup(301_101).await.is_none());
    for (user_id, checked_at) in [(85, 301_102), (86, 301_104)] {
        let check = d.next_check(checked_at - 1).await.unwrap();
        assert_eq!(
            check.user_id, user_id,
            "a checked row cannot starve the next departure"
        );
        assert_eq!(check.reason, "cleanup_before_initial_coverage");
        d.settle_member_check(&check, None, checked_at).await;
        assert!(d.next_cleanup(checked_at + 1).await.is_none());
    }
    let saved = d.member(85).await;
    assert_eq!(saved.joined_at_ms, Some(500));
    assert!(
        d.store
            .settle_member_cleanup(
                d.scope.clone(),
                MemberCleanupCandidate {
                    user_id: 85,
                    revision: saved.revision,
                },
                false,
                301_106,
            )
            .await
            .is_err(),
        "a stale candidate cannot bypass the initial-history gate"
    );

    d.commit_empty(MemberSyncPhase::Members, 301_106).await;
    d.commit_empty(MemberSyncPhase::Bans, 316_107).await;
    let ban_audit = d.claim(331_108).await;
    let mut ban_page = page(MemberSyncPhase::Audit, None, true);
    ban_page.audits = vec![audit_snap(
        101,
        85,
        Some(42),
        MemberAuditAction::Ban,
        100,
        None,
    )];
    d.commit(ban_audit, ban_page, 331_109).await;
    let unban_audit = d.claim(346_109).await;
    let mut unban_page = page(MemberSyncPhase::Audit, Some("unban:".into()), true);
    unban_page.audits = vec![audit_snap(
        102,
        85,
        Some(42),
        MemberAuditAction::Unban,
        200,
        None,
    )];
    let waiting = d.commit(unban_audit, unban_page, 346_110).await;
    assert_eq!(waiting.status, "waiting");
    assert!(
        waiting.initial_completed_at.is_none(),
        "local case backfill is pending"
    );
    assert!(d.next_cleanup(346_111).await.is_none());
    d.backfill().await;
    let completed = d.status(346_112).await;
    assert!(completed.initial_completed_at.is_some());
    assert_eq!(completed.status, "complete");
    let retained = d.member(85).await;
    assert!(retained.ever_banned && !retained.is_banned && retained.joined_at_ms == Some(500));
    let history = d.history(85, 50).await;
    assert!(history.entries.iter().any(|entry| entry.kind == "ban"));
    assert!(history.entries.iter().any(|entry| entry.kind == "unban"));
    let ordinary = d.next_cleanup(346_112).await.unwrap();
    assert_eq!(ordinary.user_id, 86);
    d.settle_cleanup(ordinary, false, 346_113).await;
    assert!(d.try_member(86).await.is_none());
    assert!(d.try_member(85).await.is_some());
}

#[tokio::test]
async fn undated_ban_snapshot_records_single_observation_even_with_failed_case() {
    let d = Dir::init().await;
    d.record_app_case(CaseAction::Ban, CaseOutcome::Failed, 88, 900, None)
        .await;
    d.commit_empty(MemberSyncPhase::Members, 1_000).await;
    let claim = d.claim(16_001).await;
    let mut bans = page(MemberSyncPhase::Bans, None, true);
    bans.bans = vec![ban_snap(86, None, None), ban_snap(88, None, None)];
    d.commit(claim, bans, 16_002).await;

    let history = d.history(86, 50).await;
    assert_eq!(history.entries.len(), 1);
    assert_eq!(history.entries[0].kind, "ban_present_state_observation");
    assert_eq!(
        (
            history.entries[0].occurred_at_ms,
            history.entries[0].observed_at_ms,
            &history.entries[0].case_id
        ),
        (None, Some(16_002), &None)
    );
    d.queue_check(86, MemberVerifyKind::Ban, "confirm_snapshot", 17_000)
        .await;
    let check = d.next_check(17_000).await.unwrap();
    d.settle_ban_check(&check, true, 17_001).await;
    assert_eq!(d.history(86, 50).await.entries.len(), 1);

    let failed_history = d.history(88, 50).await;
    assert!(
        failed_history
            .entries
            .iter()
            .any(|e| e.kind == "ban" && e.outcome.as_deref() == Some("failed"))
    );
    assert!(failed_history.entries.iter().any(|e| {
        e.kind == "ban_present_state_observation"
            && e.occurred_at_ms.is_none()
            && e.observed_at_ms == Some(16_002)
            && e.case_id.is_none()
    }));
    assert!(d.member(88).await.is_banned);
}

#[tokio::test]
async fn automatic_reconcile_runs_after_a_gap_and_rechecks_the_durable_cooldown() {
    let d = Dir::completed_backfilled().await;
    let start = 10_000;
    assert!(!d.auto_reconcile(start).await);
    d.mark_observed_gap("gateway_gap", start).await;
    let gap = d.status(start).await;
    assert_eq!(gap.automatic_reconcile_at, Some(start));
    assert_eq!(gap.status, "complete");
    assert_eq!(gap.coverage, DirectoryCoverage::Uncertain);
    let (totals, _) = d.totals_at(Vec::new(), start).await;
    assert_eq!(
        (totals.coverage, totals.next_attempt_at),
        (DirectoryCoverage::Uncertain, Some(start))
    );
    assert!(d.auto_reconcile(start).await);
    assert!(!d.auto_reconcile(start).await);
    let queued = d.status(start).await;
    assert_ne!(queued.run_id, gap.run_id);
    assert_eq!(queued.run_kind.as_deref(), Some("reconcile"));
    assert_eq!(queued.status, "queued");
    assert_eq!(d.totals().await.coverage, DirectoryCoverage::Reconciling);

    d.finish_empty_reconcile(start, start).await;
    let complete = d.status(start + 100_000).await;
    assert_eq!(complete.coverage, DirectoryCoverage::Complete);
    assert!(!complete.reconciliation_needed);
    assert_eq!(
        (complete.reconciliation_reason, complete.gap_at),
        (None, None)
    );
    assert_eq!(complete.initial_completed_at, gap.initial_completed_at);

    let cooldown = start + 6 * 60 * 60 * 1_000;
    for now in [start + 100_000, cooldown - 1] {
        d.mark_observed_gap("new_gap", now).await;
        let waiting = d.status(now).await;
        assert_eq!(waiting.automatic_reconcile_at, Some(cooldown));
        assert_eq!(waiting.coverage, DirectoryCoverage::Uncertain);
        assert_eq!(waiting.run_id, queued.run_id);
        assert!(!d.auto_reconcile(now).await);
    }
    assert!(d.auto_reconcile(cooldown).await);
    let next = d.status(cooldown).await;
    assert_ne!(next.run_id, queued.run_id);
    assert_eq!(next.coverage, DirectoryCoverage::Reconciling);
}

#[tokio::test]
async fn stalled_audit_hands_off_its_older_window_and_releases_departure_cleanup() {
    let d = Dir::completed().await;
    d.join(99, Some(500), 1_000).await;
    d.depart(99, 1_100).await;

    let audit_start = 45 * 86_400_000 + 500_000;
    d.mark_gap(CoverageGap::ShortPlannedRestart, audit_start)
        .await;
    let audit = d.claim_audit(audit_start).await;
    let start = audit_start + 60_000;
    d.store
        .defer_member_audit_recovery(
            d.scope.clone(),
            audit,
            "pagination_stalled".into(),
            start,
            audit_start + 1,
        )
        .await
        .unwrap();
    assert!(d.next_cleanup(start).await.is_none());
    assert!(d.auto_reconcile(start).await);
    d.finish_empty_reconcile(start, audit_start).await;

    let now = start + 100_000;
    assert_eq!(d.status(now).await.coverage, DirectoryCoverage::Uncertain);
    assert!(d.next_cleanup(now).await.is_none());

    // Some older stores still have local case history to finish after Discord pages.
    d.backfill().await;
    let complete = d.status(now).await;
    assert_eq!(complete.coverage, DirectoryCoverage::Complete);
    assert_eq!(complete.audit_recovery_status.as_deref(), Some("complete"));
    assert_eq!(
        (
            complete.audit_recovery_reason.as_deref(),
            complete.audit_recovery_next_attempt_at
        ),
        (None, None)
    );
    assert!(!complete.allows_member_sync_retry());
    let candidate = d.next_cleanup(now).await.unwrap();
    assert_eq!(candidate.user_id, 99);
    d.settle_cleanup(candidate, false, now + 1).await;
    assert!(d.try_member(99).await.is_none());
}

#[tokio::test]
async fn short_restart_waits_for_bounded_audit_permission_retry() {
    let d = Dir::completed().await;
    let start = 10_000;
    d.mark_gap(CoverageGap::ShortPlannedRestart, start).await;
    let audit = d.claim_audit(start).await;
    let retry = start + 3_600_000;
    d.store
        .defer_member_audit_recovery(
            d.scope.clone(),
            audit,
            "permission_denied".into(),
            retry,
            start + 1,
        )
        .await
        .unwrap();
    for now in [retry - 1, retry] {
        let sync = d.worker_status(now).await;
        assert_eq!(sync.status, "complete");
        assert_eq!(sync.coverage, DirectoryCoverage::Uncertain);
        assert_eq!(sync.automatic_reconcile_at, None);
        assert_eq!(
            sync.audit_recovery_reason.as_deref(),
            Some("permission_denied")
        );
        assert_eq!(sync.audit_recovery_next_attempt_at, Some(retry));
        assert_eq!(sync.audit_recovery_pending, now == retry);
        let (totals, _) = d.totals_at(Vec::new(), now).await;
        assert_eq!(totals.status_reason, sync.audit_recovery_reason);
        assert_eq!(totals.next_attempt_at, Some(retry));
        assert!(!d.auto_reconcile(now).await);
    }
    assert!(
        d.store
            .claim_member_audit_recovery(d.scope.clone(), 42, "worker".into(), retry - 1, 90_000)
            .await
            .unwrap()
            .is_none()
    );
    for now in [retry, retry + 15_001] {
        let audit = d.claim_audit(now).await;
        d.commit_audit(audit, Vec::new(), None, true, now + 1).await;
    }
    let complete = d.status(retry + 15_002).await;
    assert_eq!(complete.coverage, DirectoryCoverage::Complete);
    assert_eq!(complete.run_kind.as_deref(), Some("initial"));
}

#[tokio::test]
async fn automatic_reconcile_keeps_failure_reason_and_scheduled_retry_visible() {
    let d = Dir::completed().await;
    let start = 10_000;
    d.mark_observed_gap("gateway_gap", start).await;
    assert!(d.auto_reconcile(start).await);
    let claim = d.claim(start).await;
    assert_eq!(
        d.status(start).await.coverage,
        DirectoryCoverage::Reconciling
    );
    let retry_at = start + 120_000;
    d.defer(claim, "rate_limited", retry_at, start + 1).await;
    let waiting = d.totals().await;
    assert_eq!(waiting.coverage, DirectoryCoverage::Uncertain);
    assert_eq!(
        waiting.reconciliation_reason.as_deref(),
        Some("gateway_gap")
    );
    assert_eq!(waiting.gap_at, Some(start));
    assert_eq!(waiting.status_reason.as_deref(), Some("rate_limited"));
    assert_eq!(waiting.next_attempt_at, Some(retry_at));
    assert!(!d.auto_reconcile(retry_at - 1).await);
    assert!(d.try_claim(retry_at - 1).await.is_none());
    let claim = d.claim(retry_at).await;
    d.defer(claim, "permission_denied", retry_at + 60_000, retry_at)
        .await;
    let failed = d.status(retry_at + 1).await;
    assert_eq!(failed.coverage, DirectoryCoverage::Uncertain);
    assert_eq!(failed.status, "waiting");
    assert!(failed.reconciliation_needed && failed.allows_member_sync_retry());
    assert_eq!(failed.status_reason.as_deref(), Some("permission_denied"));
    assert_eq!(failed.next_attempt_at, Some(retry_at + 60_000));
    let totals = d.totals().await;
    assert_eq!(
        (totals.status_reason, totals.next_attempt_at),
        (failed.status_reason, failed.next_attempt_at)
    );
    assert!(d.try_claim(retry_at + 59_999).await.is_none());
    let resumed = d.claim(retry_at + 60_000).await;
    assert_eq!(Some(resumed.run_id), failed.run_id);
}

async fn reconcile_with_newer_gap(d: &Bound, operation_key: &str) {
    d.mark_observed_gap("first_gap", 3_000).await;
    d.action(MemberSyncAction::Reconcile, operation_key, 3_001)
        .await;
    d.commit_empty(MemberSyncPhase::Members, 3_001).await;
    d.commit_empty(MemberSyncPhase::Bans, 18_002).await;
    d.mark_observed_gap("newer_gap", 18_004).await;
    for (index, phase) in [
        MemberSyncPhase::Verify,
        MemberSyncPhase::Audit,
        MemberSyncPhase::Audit,
    ]
    .into_iter()
    .enumerate()
    {
        d.commit_empty(phase, 33_004 + index as i64 * 15_001).await;
    }
}

#[tokio::test]
async fn newer_gap_survives_reconcile_final_and_last_summary_survives_next_run() {
    let d = Dir::completed_backfilled().await;
    reconcile_with_newer_gap(&d, "first-reconcile").await;
    let completed = d.status(63_007).await;
    assert_eq!(completed.status, "complete");
    assert_ne!(completed.audit_recovery_status.as_deref(), Some("complete"));
    assert!(completed.reconciliation_needed);
    assert_eq!(
        completed.reconciliation_reason.as_deref(),
        Some("newer_gap")
    );
    assert_eq!(completed.last_success_at, Some(63_007));
    assert_eq!(completed.last_success_processed, Some(completed.processed));
    let old_summary = (
        completed.last_success_at,
        completed.last_success_processed,
        completed.last_success_inserted,
        completed.last_success_updated,
        completed.last_success_unchanged,
    );
    let next = d
        .action(MemberSyncAction::Reconcile, "second-reconcile", 80_000)
        .await;
    assert_eq!(next.processed, 0);
    assert_eq!(
        (
            next.last_success_at,
            next.last_success_processed,
            next.last_success_inserted,
            next.last_success_updated,
            next.last_success_unchanged
        ),
        old_summary
    );
    d.finish_empty_reconcile(80_000, 3_000).await;
    assert!(!d.status(140_005).await.reconciliation_needed);
}

#[tokio::test]
async fn delayed_case_backfill_finishes_run_but_cannot_clear_newer_gap() {
    let d = Dir::completed().await;
    reconcile_with_newer_gap(&d, "backfill-reconcile").await;
    assert_eq!(d.status(63_007).await.status, "waiting");
    d.backfill().await;
    let done = d.status(63_008).await;
    assert_eq!(done.status, "complete");
    assert!(done.reconciliation_needed && done.last_success_at.is_some());
    assert_eq!(done.last_success_processed, Some(done.processed));
}

#[tokio::test]
async fn version_nine_upgrade_preserves_completion_and_unknown_time_history() {
    let d = Dir::upgraded_from(
        10,
        &format!(
            "UPDATE guild_member_feature SET seed_admitted=1 WHERE guild_id=10;
             INSERT INTO guild_member_seed(guild_id,enrollment_id,bot_id,initialized_at_ms,initial_completed_at_ms,reconciliation_needed,gap_at_ms) VALUES(10,'{ENROLLMENT_A}',42,1000,2000,1,2100);
             INSERT INTO guild_member_sync(guild_id,enrollment_id,bot_id,run_id,run_kind,phase,status,processed,inserted,updated,unchanged,started_at_ms,last_success_at_ms) VALUES(10,'{ENROLLMENT_A}',42,'cccccccccccccccccccccccccccccccc','initial','complete','complete',3,1,1,1,1000,2000);
             INSERT INTO guild_member_state_observations(guild_id,enrollment_id,observation_id,user_id,kind,observed_at_ms) VALUES(10,'{ENROLLMENT_A}','dddddddddddddddddddddddddddddddd',87,'ban_absent',1500);"
        ),
    )
    .await;
    let status = d.status(3_000).await;
    assert_eq!(status.initial_completed_at, Some(2_000));
    assert!(status.reconciliation_needed);
    assert_eq!(
        (
            status.last_success_processed,
            status.last_success_inserted,
            status.last_success_updated,
            status.last_success_unchanged
        ),
        (Some(3), Some(1), Some(1), Some(1))
    );
    let history = d.history(87, 50).await;
    assert_eq!(history.entries[0].kind, "ban_absent_state_observation");
    assert_eq!(history.entries[0].occurred_at_ms, None);
    assert_eq!(d.query_one::<i64>("PRAGMA user_version").await, VERSION);
}

#[tokio::test]
async fn version_ten_upgrade_preserves_existing_run_and_marks_old_phase_counts_unknown() {
    let d = Dir::upgraded_from(
        11,
        &format!(
            "UPDATE guild_member_feature SET seed_admitted=1 WHERE guild_id=10;
             INSERT INTO guild_member_seed(guild_id,enrollment_id,bot_id,initialized_at_ms,initial_completed_at_ms,case_backfill_done) VALUES(10,'{ENROLLMENT_A}',42,1000,2000,1);
             INSERT INTO guild_member_sync(guild_id,enrollment_id,bot_id,run_id,run_kind,phase,status,processed,inserted,updated,unchanged,started_at_ms,last_success_at_ms) VALUES(10,'{ENROLLMENT_A}',42,'cccccccccccccccccccccccccccccccc','initial','complete','complete',3,1,1,1,1000,2000);"
        ),
    )
    .await;
    let status = d.status(3_000).await;
    assert_eq!(
        status.run_id.as_deref(),
        Some("cccccccccccccccccccccccccccccccc")
    );
    assert_eq!(status.last_success_at, Some(2_000));
    assert_eq!(
        (
            status.ban_processed,
            status.verify_processed,
            status.audit_processed
        ),
        (None, None, None)
    );
    assert!(status.local_history_complete);
    assert_eq!(d.query_one::<i64>("PRAGMA user_version").await, VERSION);
}

#[tokio::test]
async fn legacy_case_backfill_retains_only_confirmed_bans() {
    let d = Dir::completed().await;

    for (user_id, outcome) in [
        (81, CaseOutcome::Failed),
        (82, CaseOutcome::Uncertain),
        (83, CaseOutcome::Attempted),
        (84, CaseOutcome::Succeeded),
    ] {
        let (case_id, _) = d
            .record_app_case(CaseAction::Ban, outcome, user_id, 4_000, None)
            .await;
        // Recreate the missing projection of a legacy case after the live insert.
        d.store
            .remove_case_index_for_test(d.scope.clone(), case_id)
            .await
            .unwrap();
    }
    // Remove the row made by the live trigger before recording the departures.
    d.exec_batch(&format!(
        "DELETE FROM guild_member_directory WHERE guild_id=10 AND enrollment_id='{ENROLLMENT_A}' AND user_id=84"
    ))
    .await;
    for user_id in 81..=84 {
        d.join(user_id, Some(500), 2_000).await;
        d.depart(user_id, 3_000).await;
    }
    let confirmed_departure = d.member(84).await;
    assert!(!confirmed_departure.is_current && !confirmed_departure.ever_banned);

    d.backfill().await;
    for user_id in 81..=84 {
        let (entries, _) = d
            .case_entries(user_id, 8)
            .await
            .expect("backfill must make the legacy case readable");
        assert_eq!(
            entries.len(),
            1,
            "backfill must restore each case projection"
        );
    }
    for user_id in 81..=83 {
        assert!(
            !d.member(user_id).await.ever_banned,
            "backfill retained an unconfirmed ban"
        );
    }
    assert!(
        d.member(84).await.ever_banned,
        "backfill must retain the confirmed departure"
    );
    // All three ordinary departures remain eligible, including at the same
    // time as the confirmed historic ban, which is retained.
    for _ in 0..3 {
        let candidate = d
            .next_cleanup(303_000)
            .await
            .expect("ordinary departure remains eligible for cleanup");
        assert!((81..=83).contains(&candidate.user_id));
        d.settle_cleanup(candidate, false, 303_001).await;
    }
    assert!(d.next_cleanup(303_001).await.is_none());
}

#[tokio::test]
async fn equal_millisecond_opposite_ban_events_need_persisted_target_check() {
    let d = Dir::init().await;
    d.ban(89, 2_000).await;
    d.unban(89, 2_000).await;
    assert!(d.member(89).await.is_banned);
    let reopened = d.reopen();
    let check = reopened.next_check(2_000).await.unwrap();
    assert_eq!(
        (check.kind, check.reason.as_str()),
        (MemberVerifyKind::Ban, "ban_order_uncertain")
    );
    reopened.settle_ban_check(&check, false, 2_100).await;
    assert!(!reopened.member(89).await.is_banned);

    reopened.unban(90, 3_000).await;
    reopened.ban(90, 3_000).await;
    let check = reopened.next_check(3_000).await.unwrap();
    assert_eq!(check.reason, "ban_order_uncertain");
    reopened.settle_ban_check(&check, true, 3_100).await;
    assert!(reopened.member(90).await.is_banned);

    for (user_id, at, first_id, second_id) in [(89, 2_000, 189, 190), (90, 3_000, 191, 192)] {
        reopened
            .record_audit_case(first_id, CaseAction::Ban, user_id, at)
            .await;
        reopened
            .record_audit_case(second_id, CaseAction::Unban, user_id, at)
            .await;
        let history = reopened.history(user_id, 50).await;
        let cases: Vec<_> = history
            .entries
            .iter()
            .filter(|entry| entry.case_id.is_some())
            .collect();
        assert_eq!(
            cases.len(),
            2,
            "opposite equal-time actions keep distinct cases"
        );
        assert!(cases.iter().any(|entry| entry.kind == "ban"));
        assert!(cases.iter().any(|entry| entry.kind == "unban"));
        assert_ne!(cases[0].case_id, cases[1].case_id);
    }
}

#[tokio::test]
async fn measured_second_member_page_accounts_for_competing_paced_check() {
    let d = Dir::init().await;
    d.set_estimate(3, 1, 1, 1_001).await;
    let claim = d.claim(1_001).await;
    let mut first = page(MemberSyncPhase::Members, None, false);
    first.members = vec![observed(91, Some(500), 1_001)];
    first.next_cursor = Some("91".into());
    first.total_estimate = Some(3);
    first.page_size = 1;
    d.commit(claim, first, 1_002).await;
    assert_eq!(d.status(1_002).await.phase_finish_at, Some(61_002));
    d.queue_check(91, MemberVerifyKind::Member, "paced_check", 16_002)
        .await;
    let check = d.next_check(16_002).await.unwrap();
    d.settle_member_check(&check, Some(observed(91, Some(500), 16_003)), 16_003)
        .await;
    let claim = d.claim(31_002).await;
    let mut second = page(MemberSyncPhase::Members, Some("91".into()), false);
    second.members = vec![observed(92, Some(1_500), 31_002)];
    second.next_cursor = Some("92".into());
    second.total_estimate = Some(3);
    second.page_size = 1;
    d.commit(claim, second, 31_003).await;
    let measured: i64 = d
        .query_one("SELECT member_page_interval_ms FROM guild_member_sync WHERE guild_id=10")
        .await;
    assert_eq!(measured, 30_001);
    let status = d.status(31_003).await;
    assert_eq!(status.member_processed, Some(2));
    // The next request is due at 46_003; one member page and the terminal
    // request each take the measured 30_001 ms cycle, including the check.
    assert_eq!(status.phase_finish_at, Some(106_005));
    assert_eq!(
        d.status(32_000).await.phase_finish_at,
        status.phase_finish_at
    );
}

#[tokio::test]
async fn phase_counts_and_local_history_wait_reflect_committed_work() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    let mut members = page(MemberSyncPhase::Members, None, true);
    members.members = vec![
        observed(95, Some(500), 1_000),
        observed(96, Some(500), 1_000),
    ];
    d.commit(claim, members, 1_001).await;
    let after_members = d.status(1_001).await;
    assert_eq!(
        (
            after_members.phase.as_deref(),
            after_members.member_processed,
            after_members.ban_processed
        ),
        (Some("bans"), Some(2), Some(0))
    );
    let claim = d.claim(16_001).await;
    let mut bans = page(MemberSyncPhase::Bans, None, true);
    bans.bans = vec![ban_snap(97, None, None)];
    d.commit(claim, bans, 16_002).await;
    let after_bans = d.status(16_002).await;
    assert_eq!(
        (after_bans.phase.as_deref(), after_bans.ban_processed),
        (Some("audit"), Some(1))
    );
    let claim = d.claim(31_002).await;
    let mut audits = page(MemberSyncPhase::Audit, None, true);
    audits.audits = vec![audit_snap(
        100,
        97,
        Some(42),
        MemberAuditAction::Ban,
        10_000,
        None,
    )];
    d.commit(claim, audits, 31_003).await;
    d.commit_empty(MemberSyncPhase::Audit, 46_003).await;
    let pending = d.status(46_004).await;
    assert_eq!(
        (
            pending.phase.as_deref(),
            pending.status.as_str(),
            pending.audit_processed,
            pending.verify_processed
        ),
        (Some("complete"), "waiting", Some(1), Some(0))
    );
    assert!(!pending.local_history_complete);
    d.backfill().await;
    let done = d.status(46_005).await;
    assert!(done.local_history_complete && done.status == "complete");
    assert_eq!(
        (
            done.member_processed,
            done.ban_processed,
            done.audit_processed
        ),
        (Some(2), Some(1), Some(1))
    );
}

#[tokio::test]
async fn completed_audit_recovery_clears_only_a_short_restart_gap() {
    let d = Dir::completed().await;
    d.mark_gap(CoverageGap::ShortPlannedRestart, 3_000).await;
    let status = d.status(3_001).await;
    assert!(status.reconciliation_needed && status.gap_auto_clear);
    assert_eq!(status.gap_at, Some(3_000));
    assert_eq!(
        status.reconciliation_reason.as_deref(),
        Some("bot restarted")
    );
    assert_eq!(status.coverage, DirectoryCoverage::Reconciling);
    assert_eq!(status.automatic_reconcile_at, None);
    assert!(!d.auto_reconcile(3_001).await);
    d.finish_audit_recovery(3_001).await;
    let status = d.status(50_000).await;
    assert_eq!(status.audit_recovery_status.as_deref(), Some("complete"));
    assert!(!status.reconciliation_needed && !status.gap_auto_clear);
    assert_eq!((status.gap_at, status.reconciliation_reason), (None, None));
    // Cleanup keeps its membership-check boundary across the cleared gap.
    let gap_at: Option<i64> = d
        .query_one("SELECT gap_at_ms FROM guild_member_seed WHERE guild_id=10")
        .await;
    assert_eq!(gap_at, Some(3_000));

    // Any other pending gap keeps the warning, in either order.
    let restart = CoverageGap::ShortPlannedRestart;
    for (first, second) in [
        (restart, CoverageGap::Observed("second_gap")),
        (CoverageGap::Observed("first_gap"), restart),
    ] {
        d.mark_gap(first, 100_000).await;
        d.mark_gap(second, 100_001).await;
        let status = d.status(100_002).await;
        assert!(status.reconciliation_needed && !status.gap_auto_clear);
        d.finish_audit_recovery(100_002).await;
        let status = d.status(200_000).await;
        assert_eq!(status.audit_recovery_status.as_deref(), Some("complete"));
        assert!(
            status.reconciliation_needed,
            "{first:?} then {second:?} must need Reconcile"
        );
        d.member_write(&[
            "UPDATE guild_member_seed SET reconciliation_needed=0,reconciliation_reason=NULL,gap_at_ms=NULL WHERE guild_id=10",
        ])
        .await;
    }
}

#[tokio::test]
async fn short_restart_during_initial_import_still_needs_reconcile() {
    let d = Dir::init().await;
    d.mark_gap(CoverageGap::ShortPlannedRestart, 3_000).await;
    // No audit recovery is queued before the initial import completes, so
    // nothing in this mark can clear the gap on its own.
    let status = d.status(3_001).await;
    assert!(status.initial_completed_at.is_none());
    assert!(status.reconciliation_needed && !status.gap_auto_clear);
    assert_eq!(status.audit_recovery_status, None);
}

#[tokio::test]
async fn pending_audit_gap_blocks_cleanup_then_preserves_recovered_ban_history() {
    let d = Dir::completed_backfilled().await;
    for user in [98, 99] {
        d.join(user, Some(500), 1_000).await;
        d.depart(user, 1_100).await;
    }
    let pre_gap = d.next_cleanup(301_100).await.unwrap();
    d.mark_observed_gap("gateway_gap", 301_101).await;
    assert!(d.next_cleanup(301_102).await.is_none());
    assert!(
        d.store
            .settle_member_cleanup(d.scope.clone(), pre_gap, false, 301_102)
            .await
            .is_err()
    );
    let claim = d.claim_audit(301_101).await;
    d.commit_audit(
        claim,
        vec![audit_snap(
            101,
            98,
            Some(42),
            MemberAuditAction::Ban,
            1_200,
            None,
        )],
        None,
        true,
        301_103,
    )
    .await;
    assert!(d.next_cleanup(301_104).await.is_none());
    let claim = d.claim_audit(316_103).await;
    d.commit_audit(
        claim,
        vec![audit_snap(
            102,
            98,
            Some(42),
            MemberAuditAction::Unban,
            1_300,
            None,
        )],
        None,
        true,
        316_104,
    )
    .await;
    assert!(d.member(98).await.ever_banned);
    let history = d.history(98, 50).await;
    assert!(history.entries.iter().any(|e| e.kind == "ban"));
    assert!(history.entries.iter().any(|e| e.kind == "unban"));
    assert!(d.next_cleanup(316_105).await.is_none());
    let check = d.next_check(316_105).await.unwrap();
    assert_eq!(check.user_id, 99);
    d.settle_member_check(&check, None, 316_106).await;
    let candidate = d.next_cleanup(316_107).await.unwrap();
    assert_eq!(candidate.user_id, 99);
    d.settle_cleanup(candidate, false, 316_108).await;
    assert!(d.try_member(99).await.is_none());
    assert!(d.try_member(98).await.is_some());
}

#[tokio::test]
async fn own_audit_stages_until_exact_link_then_replay_keeps_distinct_actions() {
    let d = Dir::completed().await;
    let (app_case, app_source) = d
        .record_app_case(
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            77,
            2_100,
            Some("application reason"),
        )
        .await;
    d.mark_observed_gap("gateway_gap", 3_000).await;
    let claim = d.claim_audit(3_000).await;
    let audit = |entry_id| {
        audit_snap(
            entry_id,
            77,
            Some(42),
            MemberAuditAction::Ban,
            2_500,
            Some("audit reason"),
        )
    };
    d.commit_audit(claim, vec![audit(501), audit(502)], None, true, 3_001)
        .await;
    let reopened = d.reopen();
    assert!(
        reopened
            .store
            .case_for_source(
                reopened.scope.clone(),
                CaseSource::DiscordAudit { entry_id: 501 }
            )
            .await
            .unwrap()
            .is_none()
    );
    let mut after = None;
    let mut entries = Vec::new();
    loop {
        let p = reopened
            .store
            .member_history(reopened.scope.clone(), 77, after, 1)
            .await
            .unwrap();
        entries.extend(p.entries);
        if p.next_cursor.is_none() {
            break;
        }
        after = p.next_cursor;
    }
    assert_eq!(entries.len(), 3);
    for entry_id in ["501", "502"] {
        let entry = entries
            .iter()
            .find(|row| row.observation_id.as_deref() == Some(entry_id))
            .unwrap();
        assert_eq!(entry.kind, "ban");
        assert_eq!(entry.occurred_at_ms, Some(2_500));
        assert_eq!(
            entry.source_kind.as_deref(),
            Some("discord_audit_unresolved")
        );
        assert_eq!(entry.case_id, None);
        assert_eq!(entry.outcome.as_deref(), Some("succeeded"));
        assert_eq!(entry.reason.as_deref(), Some("audit reason"));
    }

    reopened
        .exec_batch("CREATE TRIGGER refuse_unresolved_delete BEFORE DELETE ON guild_member_unresolved_audits BEGIN SELECT RAISE(ABORT,'test rollback'); END")
        .await;
    assert!(
        reopened
            .store
            .link_case_source(
                reopened.scope.clone(),
                app_case.clone(),
                app_source.clone(),
                CaseSource::DiscordAudit { entry_id: 501 },
            )
            .await
            .is_err(),
        "failed unresolved consume must roll back the source association"
    );
    assert!(
        reopened
            .store
            .case_for_source(
                reopened.scope.clone(),
                CaseSource::DiscordAudit { entry_id: 501 }
            )
            .await
            .unwrap()
            .is_none()
    );
    reopened
        .exec_batch("DROP TRIGGER refuse_unresolved_delete")
        .await;
    reopened.link_audit(app_case.clone(), app_source, 501).await;
    assert_eq!(
        reopened
            .store
            .case_for_source(
                reopened.scope.clone(),
                CaseSource::DiscordAudit { entry_id: 501 }
            )
            .await
            .unwrap()
            .unwrap()
            .id,
        app_case
    );
    let linked = reopened.history(77, 50).await;
    assert_eq!(linked.entries.len(), 2);
    assert!(
        linked
            .entries
            .iter()
            .any(|row| row.observation_id.as_deref() == Some("502"))
    );
    let app_row = linked
        .entries
        .iter()
        .find(|row| row.case_id.is_some())
        .unwrap();
    assert_eq!(app_row.reason.as_deref(), Some("application reason"));
    assert_eq!(
        app_row.source_kind.as_deref(),
        Some("application_audit_linked")
    );

    let unban_stage = reopened.claim_audit(18_001).await;
    reopened
        .commit_audit(unban_stage, vec![], None, true, 18_002)
        .await;
    reopened.mark_observed_gap("another_gap", 20_000).await;
    let replay = reopened.claim_audit(20_000).await;
    let revision_before: i64 = reopened
        .query_one("SELECT revision FROM guild_member_directory WHERE guild_id=10 AND user_id=77")
        .await;
    reopened
        .commit_audit(replay, vec![audit(501), audit(502)], None, true, 20_001)
        .await;
    let revision_after: i64 = reopened
        .query_one("SELECT revision FROM guild_member_directory WHERE guild_id=10 AND user_id=77")
        .await;
    assert_eq!(
        revision_after, revision_before,
        "replayed audit should not rewrite an already retained profile"
    );
    assert_eq!(reopened.history(77, 50).await.entries.len(), 2);
    let (second_case, second_source) = reopened
        .record_app_case(
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            77,
            2_200,
            Some("second action"),
        )
        .await;
    reopened
        .link_audit(second_case.clone(), second_source, 502)
        .await;
    let distinct = reopened.history(77, 50).await;
    assert_eq!(distinct.entries.len(), 2);
    assert!(
        distinct
            .entries
            .iter()
            .any(|row| row.case_id.as_deref() == Some(app_case.as_str()))
    );
    assert!(
        distinct
            .entries
            .iter()
            .any(|row| row.case_id.as_deref() == Some(second_case.as_str()))
    );
    assert_ne!(app_case, second_case);
}

#[tokio::test]
async fn removed_application_case_consumes_exact_staged_audit_as_tombstone() {
    let d = Dir::completed().await;
    let (case_id, app_source) = d
        .record_app_case(
            CaseAction::Unban,
            CaseOutcome::Succeeded,
            78,
            2_100,
            Some("private application reason"),
        )
        .await;
    d.mark_observed_gap("gateway_gap", 3_000).await;
    let claim = d.claim_audit(3_000).await;
    d.commit_audit(
        claim,
        vec![audit_snap(
            503,
            78,
            Some(42),
            MemberAuditAction::Unban,
            2_500,
            Some("audit reason"),
        )],
        None,
        true,
        3_001,
    )
    .await;
    assert!(
        d.store
            .remove_case(d.scope.clone(), case_id.clone())
            .await
            .unwrap()
    );
    let reopened = d.reopen();
    assert!(
        reopened
            .history(78, 50)
            .await
            .entries
            .iter()
            .any(|entry| entry.observation_id.as_deref() == Some("503"))
    );
    reopened.link_audit(case_id.clone(), app_source, 503).await;
    let replay = reopened
        .store
        .case_for_source(
            reopened.scope.clone(),
            CaseSource::DiscordAudit { entry_id: 503 },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replay.id, case_id);
    assert!(replay.removed);
    assert!(
        reopened.history(78, 50).await.entries.is_empty(),
        "exact late link leaves only the removed-case replay key"
    );
}

#[tokio::test]
async fn version_eleven_upgrade_keeps_completed_seed_and_reconcile_cursor() {
    let d = Dir::upgraded_from(
        12,
        &format!(
            "UPDATE guild_member_feature SET seed_admitted=1 WHERE guild_id=10;
             INSERT INTO guild_member_seed(guild_id,enrollment_id,bot_id,initialized_at_ms,initial_completed_at_ms,case_backfill_done) VALUES(10,'{ENROLLMENT_A}',42,1000,2000,1);
             INSERT INTO guild_member_sync(guild_id,enrollment_id,bot_id,run_id,run_kind,phase,status,cursor,started_at_ms,member_processed,ban_processed,verify_processed,audit_processed) VALUES(10,'{ENROLLMENT_A}',42,'cccccccccccccccccccccccccccccccc','reconcile','members','queued','123',2100,7,2,1,3);"
        ),
    )
    .await;
    let status = d.init(3_000).await;
    assert_eq!(status.initial_completed_at, Some(2_000));
    assert_eq!(
        status.run_id.as_deref(),
        Some("cccccccccccccccccccccccccccccccc")
    );
    assert_eq!(status.member_processed, Some(7));
    assert_eq!(d.claim(3_000).await.cursor.as_deref(), Some("123"));
    assert_eq!(d.query_one::<i64>("PRAGMA user_version").await, VERSION);
    let unresolved_table: i64 = d
        .query_one("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='guild_member_unresolved_audits'")
        .await;
    assert_eq!(unresolved_table, 1);
}

#[tokio::test]
async fn gateway_ban_identity_updates_saved_names_without_losing_nickname_or_order() {
    let d = Dir::init().await;

    // The user was absent from the seed. A later Gateway ban supplies real
    // identity even though the directory has no prior member row to enrich.
    d.ban_id(501, 2_000, "BanUser", Some("Ban Display")).await;
    let banned = d.member(501).await;
    assert_eq!(
        (banned.username.as_deref(), banned.global_name.as_deref()),
        (Some("BanUser"), Some("Ban Display"))
    );
    assert!(banned.is_banned && banned.ever_banned);
    for name in ["banuser", "ban display", "501"] {
        assert_eq!(
            d.search(Some(name), MemberStatusFilter::Banned)
                .await
                .members
                .len(),
            1,
            "ban identity must be searchable by name and ID"
        );
    }
    d.unban_id(501, 3_000, "UnbanUser", None).await;
    let unbanned = d.member(501).await;
    assert_eq!(
        (
            unbanned.username.as_deref(),
            unbanned.global_name.as_deref()
        ),
        (Some("UnbanUser"), None)
    );
    assert!(!unbanned.is_banned && unbanned.ever_banned);
    assert_eq!(
        d.search(Some("unbanuser"), MemberStatusFilter::PreviouslyBanned)
            .await
            .members
            .len(),
        1
    );
    assert!(
        d.search(Some("ban display"), MemberStatusFilter::All)
            .await
            .members
            .is_empty()
    );

    d.observe(MemberObservation {
        username: Some(Some("MemberUser".into())),
        global_name: Some(Some("Member Display".into())),
        nickname: Some(Some("Favorite Nick".into())),
        ..observed(502, Some(1_200), 1_500)
    })
    .await;
    d.ban_id(502, 2_000, "Current Ban", Some("Current Global"))
        .await;
    let known = d.member(502).await;
    assert_eq!(
        (
            known.nickname.as_deref(),
            known.username.as_deref(),
            known.global_name.as_deref()
        ),
        (
            Some("Favorite Nick"),
            Some("Current Ban"),
            Some("Current Global")
        )
    );
    assert_eq!(
        d.search(Some("favorite nick"), MemberStatusFilter::Banned)
            .await
            .members
            .len(),
        1
    );
    // An older opposite event must be verified and must not overwrite names.
    d.unban_id(502, 1_900, "Stale Name", None).await;
    let after_stale = d.member(502).await;
    assert!(after_stale.is_banned);
    assert_eq!(
        (
            after_stale.username.as_deref(),
            after_stale.global_name.as_deref()
        ),
        (Some("Current Ban"), Some("Current Global"))
    );
    d.ban_id(502, 2_100, "Fresh Ban", None).await;
    let refreshed = d.member(502).await;
    assert_eq!(
        (
            refreshed.username.as_deref(),
            refreshed.global_name.as_deref(),
            refreshed.nickname.as_deref()
        ),
        (Some("Fresh Ban"), None, Some("Favorite Nick"))
    );
}

async fn departed_member(d: &Bound, user_id: i64) {
    complete_for_checks(&d.store, &d.scope).await;
    d.observe(MemberObservation {
        username: Some(Some("Leaver".into())),
        ..observed(user_id, Some(1_500), 2_000)
    })
    .await;
    d.depart(user_id, 2_500).await;
}

#[tokio::test]
async fn confirmed_unban_and_audit_alias_retention_rules() {
    // 1) Confirmed unban without prior local ban retains departed member.
    let d = Dir::ready().await;
    departed_member(&d, 60).await;
    let before = d.member(60).await;
    assert!(!before.is_banned && !before.ever_banned);
    d.unban(60, 2_600).await;
    let retained = d.member(60).await;
    assert!(!retained.is_banned && retained.ever_banned && retained.joined_at_ms == Some(1_500));

    // 2) Audit alias before recovery retains a confirmed unban.
    d.observe(MemberObservation {
        username: Some(Some("Leaver".into())),
        ..observed(61, Some(1_500), 2_000)
    })
    .await;
    d.depart(61, 2_500).await;
    let (case_id, app_source) = d
        .record_app_case(
            CaseAction::Unban,
            CaseOutcome::Succeeded,
            61,
            2_600,
            Some("command unban"),
        )
        .await;
    assert!(!d.member(61).await.ever_banned);
    d.link_audit(case_id, app_source, 9001).await;
    let retained = d.member(61).await;
    assert!(retained.ever_banned && !retained.is_banned);

    // 3) Re-linking an audit that is already attached still retains the unban.
    d.observe(MemberObservation {
        username: Some(Some("Leaver".into())),
        ..observed(71, Some(1_500), 2_000)
    })
    .await;
    d.depart(71, 2_500).await;
    let (case_id, app_source) = d
        .record_app_case(CaseAction::Unban, CaseOutcome::Succeeded, 71, 2_500, None)
        .await;
    d.link_audit(case_id.clone(), app_source.clone(), 9004)
        .await;
    d.member_write(&[
        "UPDATE guild_member_directory SET ever_banned=0 WHERE guild_id=10 AND user_id=71",
    ])
    .await;
    d.link_audit(case_id, app_source, 9004).await;
    assert!(d.member(71).await.ever_banned);

    d.backfill().await;
    assert!(d.next_cleanup(400_000).await.is_none());
    assert!(
        d.next_check(400_000).await.is_none(),
        "retained members must not be queued for departure cleanup"
    );

    // 4) Recovery before alias retains confirmed unban, while attempted unban does not.
    let d = Dir::ready().await;
    departed_member(&d, 62).await;
    d.mark_observed_gap("gateway_gap", 3_000).await;
    let claim = d.claim_audit(3_000).await;
    d.commit_audit(
        claim,
        vec![audit_snap(
            9002,
            62,
            Some(42),
            MemberAuditAction::Unban,
            2_700,
            None,
        )],
        None,
        true,
        3_001,
    )
    .await;
    assert!(d.member(62).await.ever_banned);
    let (case_id, app_source) = d
        .record_app_case(CaseAction::Unban, CaseOutcome::Succeeded, 62, 2_700, None)
        .await;
    d.link_audit(case_id, app_source, 9002).await;
    assert!(d.member(62).await.ever_banned);

    departed_member(&d, 63).await;
    let (noop_case, noop_source) = d
        .record_app_case(
            CaseAction::Unban,
            CaseOutcome::Attempted,
            63,
            2_800,
            Some("already unbanned"),
        )
        .await;
    d.link_audit(noop_case, noop_source, 9003).await;
    assert!(!d.member(63).await.ever_banned);
}

#[tokio::test]
async fn contested_ban_and_unban_events_always_request_polarity_check() {
    let d = Dir::init().await;
    // Unban then contested ban requests check and settles banned.
    d.unban(64, 4_000).await;
    d.store
        .observe_ban_contested(d.scope.clone(), 64, 5_000, "User".into(), None)
        .await
        .unwrap();
    assert!(d.member(64).await.is_banned);
    let check = d.next_check(5_000).await.unwrap();
    assert_eq!(
        (check.kind, check.reason.as_str()),
        (MemberVerifyKind::Ban, "ban_order_uncertain")
    );
    d.settle_ban_check(&check, true, 5_100).await;

    // Ban then contested unban requests check.
    d.ban(65, 6_000).await;
    d.store
        .observe_unban_contested(d.scope.clone(), 65, 7_000, "User".into(), None)
        .await
        .unwrap();
    assert!(!d.member(65).await.is_banned);
    let check = d.next_check(7_000).await.unwrap();
    assert_eq!(
        (check.user_id, check.reason.as_str()),
        (65, "ban_order_uncertain")
    );
    d.settle_ban_check(&check, false, 7_100).await;

    // Contested repeat of the current polarity still requests a check.
    d.unban(70, 8_000).await;
    d.store
        .observe_unban_contested(d.scope.clone(), 70, 9_000, "User".into(), None)
        .await
        .unwrap();
    assert!(!d.member(70).await.is_banned);
    let check = d.next_check(9_000).await.unwrap();
    assert_eq!(
        (check.user_id, check.reason.as_str()),
        (70, "ban_order_uncertain")
    );
}

#[tokio::test]
async fn sync_status_counts_due_absence_rows_except_for_worker_status() {
    let d = Dir::ready().await;
    departed_member(&d, 88).await;
    assert_eq!(d.status(400_000).await.unseen_candidate_count, 1);
    assert_eq!(d.status(2_500).await.unseen_candidate_count, 0);
    let dashboard = d.dashboard_status(400_000).await;
    let worker = d.worker_status(400_000).await;
    assert_eq!(dashboard.unseen_candidate_count, 1);
    assert_eq!(worker.unseen_candidate_count, 0);
    assert_eq!(worker.status, dashboard.status);
    assert_eq!(worker.next_attempt_at, dashboard.next_attempt_at);
}

#[tokio::test]
async fn newer_unchanged_member_observations_fence_delayed_names() {
    let d = Dir::init().await;
    let mut current = MemberObservation {
        username: Some(Some("Ada".into())),
        ..observed(81, Some(500), 1_000)
    };
    d.observe(current.clone()).await;

    let mut unchanged = current.clone();
    unchanged.is_join = false;
    unchanged.observed_at_ms = 2_000;
    d.observe(unchanged).await;
    let mut delayed = current.clone();
    delayed.is_join = false;
    delayed.observed_at_ms = 1_500;
    delayed.username = Some(Some("Older".into()));
    d.observe(delayed.clone()).await;
    assert_eq!(d.member(81).await.username.as_deref(), Some("Ada"));

    let claim = d.claim(2_000).await;
    let mut roster = page(MemberSyncPhase::Members, None, true);
    current.observed_at_ms = 3_000;
    roster.members = vec![current];
    d.commit(claim, roster, 3_001).await;
    delayed.observed_at_ms = 2_500;
    d.observe(delayed).await;
    assert_eq!(d.member(81).await.username.as_deref(), Some("Ada"));
}

#[tokio::test]
async fn ban_page_fences_delayed_unban_and_discards_mid_fetch_unban() {
    // 1) Unchanged ban page fences a delayed unban with an older timestamp.
    let d = Dir::init().await;
    d.ban_id(82, 1_000, "Ada", None).await;
    d.commit_empty(MemberSyncPhase::Members, 1_000).await;
    let claim = d.claim(16_001).await;
    let mut bans = page(MemberSyncPhase::Bans, None, true);
    bans.bans.push(ban_snap(82, Some("Ada"), None));
    d.commit(claim, bans, 16_002).await;
    d.unban(82, 15_000).await;
    assert!(d.member(82).await.is_banned);

    // 2) Ban page claim is discarded when an unban commits during fetch.
    let d = Dir::init().await;
    d.ban_id(86, 1_000, "Ada", None).await;
    d.commit_empty(MemberSyncPhase::Members, 1_000).await;
    let claim = d.claim(16_001).await;
    d.unban(86, 16_002).await;
    let mut bans = page(MemberSyncPhase::Bans, None, true);
    bans.bans.push(ban_snap(86, Some("Ada"), None));
    assert!(d.try_commit(claim, bans, 16_003).await.is_err());
    assert!(!d.member(86).await.is_banned);
}

#[tokio::test]
async fn import_progress_accepts_more_than_one_thousand_ready_guilds() {
    let d = Dir::init().await;
    d.set_estimate(1, 100, 1_001, 1_001).await;
    let claim = d.claim(1_001).await;
    let mut first = page(MemberSyncPhase::Members, None, true);
    first.members = vec![observed(83, Some(500), 1_001)];
    first.active_guild_count = 1_001;
    let status = d.commit(claim, first, 1_002).await;
    assert_eq!(
        (status.processed, status.phase.as_deref()),
        (1, Some("bans"))
    );
}

#[tokio::test]
async fn replaced_target_check_rejects_old_result_and_failure_at_the_same_millisecond() {
    let d = Dir::init().await;
    d.join(84, Some(500), 1_000).await;
    d.queue_check(84, MemberVerifyKind::Member, "coverage_uncertain", 2_000)
        .await;
    let old = d.next_check(2_000).await.unwrap();
    d.queue_check(84, MemberVerifyKind::Member, "coverage_uncertain", 2_000)
        .await;
    let newer = d.next_check(2_000).await.unwrap();
    assert!(newer.requested_at_ms > old.requested_at_ms);
    assert!(
        d.store
            .defer_member_target_check(d.scope.clone(), old.clone(), 10_000)
            .await
            .is_err()
    );
    assert!(
        d.store
            .settle_member_target_check(
                d.scope.clone(),
                old.clone(),
                member_verification(&old, None),
                2_100
            )
            .await
            .is_err()
    );
    assert!(d.member(84).await.is_current);
    assert_eq!(
        d.next_check(2_100).await.unwrap().requested_at_ms,
        newer.requested_at_ms
    );
}

#[tokio::test]
async fn stale_check_refresh_only_requeues_the_same_stored_work_item() {
    let d = Dir::init().await;
    let original = observed(85, Some(500), 1_000);
    d.observe(original.clone()).await;
    d.queue_check(85, MemberVerifyKind::Member, "old_reason", 1_100)
        .await;
    let old = d.next_check(1_100).await.unwrap();
    d.queue_check(85, MemberVerifyKind::Member, "new_reason", 1_200)
        .await;
    assert!(
        !d.store
            .refresh_stale_member_target_check(d.scope.clone(), old, 1_300)
            .await
            .unwrap()
    );
    let current = d.next_check(1_300).await.unwrap();
    assert_eq!(current.reason, "new_reason");

    let mut unchanged = original;
    unchanged.is_join = false;
    unchanged.observed_at_ms = 2_000;
    d.observe(unchanged).await;
    assert!(
        d.store
            .settle_member_target_check(
                d.scope.clone(),
                current.clone(),
                member_verification(&current, None),
                2_100,
            )
            .await
            .is_err()
    );
    assert!(
        d.store
            .refresh_stale_member_target_check(d.scope.clone(), current.clone(), 2_100)
            .await
            .unwrap()
    );
    let refreshed = d.next_check(2_100).await.unwrap();
    assert_eq!(refreshed.reason, "new_reason");
    assert!(refreshed.revision > current.revision);
    assert!(d.member(85).await.is_current);
}

#[tokio::test]
async fn configured_large_roster_and_ban_pages_commit_with_one_cursor_each() {
    let d = Dir::init().await;
    let claim = d.claim(1_000).await;
    let mut members = page(MemberSyncPhase::Members, None, false);
    members.members = (1_000..1_500)
        .map(|id| observed(id, Some(500), 1_000))
        .collect();
    members.next_cursor = Some("1499".into());
    members.page_size = 500;
    assert_eq!(d.commit(claim, members, 1_001).await.processed, 500);
    let claim = d.claim(16_001).await;
    let mut terminal = page(MemberSyncPhase::Members, claim.cursor.clone(), true);
    terminal.page_size = 500;
    d.commit(claim, terminal, 16_002).await;
    let claim = d.claim(31_002).await;
    let mut bans = page(MemberSyncPhase::Bans, None, false);
    bans.bans = (2_000..2_500)
        .map(|id| ban_snap(id, Some("Ada"), Some("reason")))
        .collect();
    bans.next_cursor = Some("2499".into());
    bans.page_size = 500;
    assert_eq!(d.commit(claim, bans, 31_003).await.ban_processed, Some(500));
}

const QUERY_COUNT_GUILD: i64 = 424_242;
const MEMBER_PAGE_CAP: usize = 500;
/// Lookup, set-based writes, revision bump, and the last-seen update.
const STATEMENTS_PER_MEMBER_BATCH: u64 = 16;
/// Claim seed read plus status() after the page, with a small fixed margin.
const STATEMENTS_PER_MEMBER_PAGE: u64 = 8;

fn member_batches(members: u64) -> u64 {
    let batch =
        u64::try_from(super::super::member_directory::MEMBER_PAGE_WRITE_BATCH_SIZE).unwrap();
    members.div_ceil(batch)
}

fn member_pages(members: u64) -> u64 {
    members.div_ceil(u64::try_from(MEMBER_PAGE_CAP).unwrap())
}

fn member_statement_bound(members: u64) -> u64 {
    STATEMENTS_PER_MEMBER_BATCH * member_batches(members)
        + STATEMENTS_PER_MEMBER_PAGE * member_pages(members)
}

async fn ready_guild(guild_id: i64) -> (Fixture, GuildDataStore, GuildDataScope) {
    let f = Fixture::new();
    let (reg, store) = f.shared_store().await;
    let placement = f.placement(&reg, guild_id).await;
    store
        .bind_initial_placement(placement.clone())
        .await
        .unwrap();
    let scope = GuildDataScope::new(
        placement,
        crate::db::GuildEnrollment {
            guild_id,
            id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            joined_at_ns: 100,
        },
    )
    .unwrap();
    store.bind_initial_membership(scope.clone()).await.unwrap();
    (f, store, scope)
}

async fn commit_roster(
    store: &GuildDataStore,
    scope: &GuildDataScope,
    members: &[MemberObservation],
    mut now_ms: i64,
) -> (u64, i64, MemberSyncStatus) {
    begin_member_sync_statement_count(scope.guild_id());
    let mut status = None;
    for chunk in members.chunks(MEMBER_PAGE_CAP) {
        let claim = store
            .claim_member_sync(scope.clone(), 42, "worker".into(), now_ms, 90_000)
            .await
            .unwrap()
            .expect("member page is due");
        assert_eq!(claim.phase, MemberSyncPhase::Members);
        let mut page = page(MemberSyncPhase::Members, claim.cursor.clone(), false);
        page.members = chunk.to_vec();
        page.next_cursor = Some(format!("{}", chunk.last().unwrap().user_id));
        page.page_size = u16::try_from(MEMBER_PAGE_CAP).unwrap();
        page.total_estimate = Some(i64::try_from(members.len()).unwrap());
        page.pace_ms = 15_000;
        status = Some(
            store
                .commit_member_page(scope.clone(), claim, page, now_ms)
                .await
                .unwrap(),
        );
        now_ms = now_ms.saturating_add(20_000);
    }
    (
        member_sync_statement_count(scope.guild_id()),
        now_ms,
        status.unwrap(),
    )
}

fn assert_member_statement_bound(kind: &str, members: u64, queries: u64) {
    let bound = member_statement_bound(members);
    assert!(
        queries > 0,
        "{kind} for {members} members counted no statements"
    );
    let batch =
        u64::try_from(super::super::member_directory::MEMBER_PAGE_WRITE_BATCH_SIZE).unwrap();
    assert!(
        queries < members || members <= batch,
        "{kind} for {members} members issued {queries} statements"
    );
    assert!(
        queries <= bound,
        "{kind} for {members} members issued {queries} statements, above batch bound {bound}"
    );
}

async fn ready_with_probe(
    probe: &std::sync::Arc<crate::db_compat::StartupProbe>,
) -> (Fixture, GuildDataStore, GuildDataScope) {
    let _guard = crate::db_compat::enter_startup_probe(Some(probe.clone()));
    ready().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_commits_with_hrana_latency_within_transaction_lifetime() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::completed().await;
    let owner = "ab".repeat(16);
    claim_bot(
        &d.f.catalog,
        &owner,
        crate::control::now_ms().saturating_add(120_000),
    )
    .await;
    let generation = d.f.catalog.leased_generation().unwrap();
    d.store.raise_writer_epoch(generation).await.unwrap();
    // ~350 ms per request is the reported remote latency. Both databases are
    // delayed, and the writer lease plus epoch check are armed. The whole
    // guild write transaction, including COMMIT, has to finish inside 5 s.
    let elapsed = std::sync::Arc::default();
    let (_core_fixture, core_db) = HranaFixture::modeled_latency_database(
        &d.f.catalog_path,
        Duration::from_millis(350),
        Duration::from_secs(5),
        std::sync::Arc::clone(&elapsed),
    )
    .await;
    core_db.arm_writer_term(&owner, generation);
    let (fixture, db) = HranaFixture::modeled_latency_database(
        &d.f.store_path,
        Duration::from_millis(350),
        Duration::from_secs(5),
        elapsed,
    )
    .await;
    let remote = Bound {
        store: GuildDataStore::from_parts_for_test(db, d.store.expected.clone(), None)
            .with_core_write_fence(core_db),
        scope: d.scope.clone(),
    };
    assert!(remote.store.test_db().is_remote());

    remote
        .try_mark_gap(CoverageGap::Observed("gateway_gap"), 3_000)
        .await
        .expect("coverage-gap mark must commit within the provider lifetime");
    fixture.assert_committed_within_lifetime(1);
    // Read independently from SQLite: the HTTP fixture cannot manufacture the
    // mark or the audit recovery row by returning a successful response.
    let marked = d.status(3_001).await;
    assert!(marked.reconciliation_needed);
    assert_eq!(marked.reconciliation_reason.as_deref(), Some("gateway_gap"));
    assert_eq!(marked.initial_completed_at, Some(2_000));
    assert_eq!(marked.audit_recovery_status.as_deref(), Some("queued"));

    d.claim_audit(3_001).await;
    // A running recovery must see the second statement in the Hrana batch,
    // even when the first INSERT/UPSERT does not update the existing row.
    remote.mark_observed_gap("newer_gap", 4_000).await;
    fixture.assert_committed_within_lifetime(2);
    let persisted = d.store.test_db().with_conn(|conn| {
        conn.query_row(
            "SELECT s.reconciliation_needed,s.reconciliation_reason,s.gap_at_ms,s.gap_generation,a.status,a.restart_requested_at_ms FROM guild_member_seed s JOIN guild_member_audit_recovery a USING(guild_id,enrollment_id) WHERE s.guild_id=10",
            (),
            |row| Ok((row.get::<bool>(0)?, row.get::<String>(1)?, row.get::<i64>(2)?, row.get::<i64>(3)?, row.get::<String>(4)?, row.get::<Option<i64>>(5)?)),
        )
    }).await.unwrap();
    assert_eq!(
        persisted,
        (
            true,
            "newer_gap".into(),
            4_000,
            2,
            "running".into(),
            Some(4_000)
        )
    );
}

async fn coverage_gap_persisted_mark(
    store: &GuildDataStore,
) -> (bool, Option<String>, i64, i64, i64) {
    store
        .test_db()
        .with_conn(|conn| {
            conn.query_row(
                "SELECT s.reconciliation_needed,s.reconciliation_reason,s.gap_generation,s.directory_revision,(SELECT COUNT(*) FROM guild_member_audit_recovery a WHERE a.guild_id=s.guild_id)+(SELECT COUNT(*) FROM mutation_receipts) FROM guild_member_seed s WHERE s.guild_id=10",
                (),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
        })
        .await
        .unwrap()
}

async fn setup_armed_coverage_gap(http: bool) -> (Dir, Option<HranaFixture>, Bound) {
    let d = Dir::completed().await;
    let owner = "ab".repeat(16);
    claim_bot(&d.f.catalog, &owner, crate::control::now_ms()).await;
    d.store
        .raise_writer_epoch(d.f.catalog.leased_generation().unwrap())
        .await
        .unwrap();
    let (fixture, store) = if http {
        let (fixture, remote) = d.remote_delayed().await;
        (Some(fixture), remote.store)
    } else {
        (
            None,
            GuildDataStore::from_parts_for_test(
                d.store.test_db().clone(),
                d.store.expected.clone(),
                None,
            ),
        )
    };
    let armed = Bound {
        store: store.with_core_write_fence(d.f.catalog.clone()),
        scope: d.scope.clone(),
    };
    (d, fixture, armed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_rolls_back_when_epoch_changes_before_commit() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    for http in [false, true] {
        let (d, _fixture, remote) = setup_armed_coverage_gap(http).await;
        let before = coverage_gap_persisted_mark(&d.store).await;
        let path = d.f.store_path.clone();
        super::super::member_directory::test_set_coverage_gap_after_writer_fence(
            remote.store.test_db().path(),
            Some(Box::new(move || {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch_bounded(
                    "UPDATE guild_writer_epoch SET generation=generation+1 WHERE singleton=1",
                    SCHEMA_BATCH_LIMIT,
                )
                .unwrap();
            })),
        );
        let error = remote
            .try_mark_gap(CoverageGap::Observed("gateway_gap"), 3_000)
            .await
            .unwrap_err();
        super::super::member_directory::test_set_coverage_gap_after_writer_fence(
            remote.store.test_db().path(),
            None,
        );
        assert!(super::lease_rejected(&error), "http={http}: {error:#}");
        assert_eq!(coverage_gap_persisted_mark(&d.store).await, before);
        assert!(!before.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_requires_the_replacement_epoch_over_http() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::completed().await;
    let (fixture, remote) = d.remote_delayed().await;
    let remote = Bound {
        store: remote.store.with_core_write_fence(d.f.catalog.clone()),
        scope: d.scope.clone(),
    };
    // First no epoch exists; then the old epoch remains until propagation.
    for (index, owner) in ["ab".repeat(16), "cd".repeat(16)].into_iter().enumerate() {
        claim_bot(&d.f.catalog, &owner, crate::control::now_ms()).await;
        let before = coverage_gap_persisted_mark(&d.store).await;
        let now = 3_000 + index as i64;
        let error = remote
            .try_mark_gap(CoverageGap::Observed("gateway_gap"), now)
            .await
            .unwrap_err();
        assert!(super::lease_rejected(&error), "{error:#}");
        assert_eq!(coverage_gap_persisted_mark(&d.store).await, before);
        let generation = d.f.catalog.leased_generation().unwrap();
        assert_eq!(generation, index as i64 + 1);
        remote.store.raise_writer_epoch(generation).await.unwrap();
        remote.mark_observed_gap("gateway_gap", now).await;
        let after = coverage_gap_persisted_mark(&d.store).await;
        assert!(after.0);
        assert_eq!(
            after.2,
            before.2 + 1,
            "one durable mark per accepted generation"
        );
        crate::db::release_active_bot(&d.f.catalog, &owner)
            .await
            .unwrap();
    }
    fixture.assert_committed_within_lifetime(4);
}

#[derive(Clone, Copy)]
enum AdmittedLeaseLoss {
    Deleted,
    Replaced,
    DeletedAndCleared,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_rolls_back_on_lease_loss_before_commit() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    for http in [false, true] {
        for kind in [
            AdmittedLeaseLoss::Deleted,
            AdmittedLeaseLoss::Replaced,
            AdmittedLeaseLoss::DeletedAndCleared,
        ] {
            let (d, _fixture, remote) = setup_armed_coverage_gap(http).await;
            let before = coverage_gap_persisted_mark(&d.store).await;
            let catalog = d.f.catalog.clone();
            let path = d.f.catalog_path.clone();
            super::super::member_directory::test_set_coverage_gap_after_batch(
                remote.store.test_db().path(),
                Some(Box::new(move || {
                    let conn = Connection::open(&path).unwrap();
                    match kind {
                        AdmittedLeaseLoss::Deleted => {
                            conn.execute_batch_bounded(
                                "DELETE FROM meta WHERE key='active_bot_lease'",
                                SCHEMA_BATCH_LIMIT,
                            )
                            .unwrap();
                        }
                        AdmittedLeaseLoss::Replaced => {
                            let replacement = "cd".repeat(16);
                            let expires = crate::control::now_ms().saturating_add(120_000);
                            let changed = conn
                                .execute_bounded(
                                    "UPDATE meta SET value=?1 WHERE key='active_bot_lease'",
                                    params![format!("{replacement} {expires}")],
                                    SCHEMA_BATCH_LIMIT,
                                )
                                .unwrap();
                            assert_eq!(changed, 1);
                            let generation = catalog.leased_generation().unwrap_or(1);
                            catalog.arm_writer_term(&replacement, generation);
                        }
                        AdmittedLeaseLoss::DeletedAndCleared => {
                            let changed = conn
                                .execute_bounded(
                                    "DELETE FROM meta WHERE key='active_bot_lease'",
                                    params![],
                                    SCHEMA_BATCH_LIMIT,
                                )
                                .unwrap();
                            assert_eq!(changed, 1);
                            catalog.restore_lease_owner(None);
                        }
                    }
                })),
            );
            let error = remote
                .try_mark_gap(CoverageGap::Observed("gateway_gap"), 3_000)
                .await
                .unwrap_err();
            super::super::member_directory::test_set_coverage_gap_after_batch(
                remote.store.test_db().path(),
                None,
            );
            assert!(super::lease_rejected(&error), "http={http}: {error:#}");
            assert_eq!(coverage_gap_persisted_mark(&d.store).await, before);
            assert!(!before.0);
        }
    }
}

#[tokio::test]
async fn coverage_gap_receipt_admission_fails_before_begin() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let d = Dir::with_probe(&probe).await;
    complete_for_checks(&d.store, &d.scope).await;
    d.exec_batch(
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT); INSERT INTO meta(key,value) VALUES('restore_fence','1');",
    )
    .await;
    let queries_before_admission = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let queries_for_hook = queries_before_admission.clone();
    let probe_for_hook = probe.clone();
    super::super::member_directory::test_set_coverage_gap_after_revision_snapshot(
        d.store.test_db().path(),
        Some(Box::new(move || {
            queries_for_hook.store(
                probe_for_hook.queries(),
                std::sync::atomic::Ordering::Relaxed,
            );
        })),
    );
    let immediate = probe.immediate();
    let error = d
        .try_mark_gap(CoverageGap::Observed("gateway_gap"), 3_000)
        .await
        .unwrap_err();
    super::super::member_directory::test_set_coverage_gap_after_revision_snapshot(
        d.store.test_db().path(),
        None,
    );
    assert!(
        error.to_string().contains("restore is in progress"),
        "{error:#}"
    );
    assert_eq!(
        probe.immediate(),
        immediate,
        "restore admission must fail before BEGIN IMMEDIATE"
    );
    assert_eq!(
        probe.queries() - queries_before_admission.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "receipt admission must read the restore fence in a single query"
    );
    assert!(!d.status(3_001).await.reconciliation_needed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_restore_fence_after_admission_rolls_back() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    for (meta_present, meta_name) in [
        (true, "meta"),
        (false, "meta"),
        (false, "META"),
        (false, "mEtA"),
    ] {
        let d = Dir::completed().await;
        if meta_present {
            d.exec_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT); INSERT INTO meta(key,value) VALUES('restore_fence','0');",
            )
            .await;
        }
        let (_fixture, remote) = d.remote_delayed().await;
        remote.mark_observed_gap("first_gap", 3_000).await;
        let before = coverage_gap_persisted_mark(&d.store).await;
        let local_for_hook = d.store.clone();
        super::super::member_directory::test_set_coverage_gap_after_receipt_admission(
            remote.store.test_db().path(),
            Some(Box::new(move || {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.block_on(async {
                        local_for_hook
                            .test_db()
                            .with_conn(move |conn| {
                                let mut tx = conn.transaction_primary_write()?;
                                tx.ensure_mutation_receipt()?;
                                if !meta_present {
                                    tx.execute_batch_bounded(
                                        &format!("CREATE TABLE {meta_name}(key TEXT PRIMARY KEY, value TEXT); INSERT INTO meta(key,value) VALUES('restore_fence','0');"),
                                        SCHEMA_BATCH_LIMIT,
                                    )?;
                                }
                                tx.execute_bounded(
                                    "UPDATE meta SET value='1' WHERE key='restore_fence'",
                                    (),
                                    4096,
                                )?;
                                tx.commit()?;
                                Ok(())
                            })
                            .await
                            .unwrap();
                    });
                }
            })),
        );
        let error = remote
            .try_mark_gap(CoverageGap::Observed("second_gap"), 4_000)
            .await
            .unwrap_err();
        super::super::member_directory::test_set_coverage_gap_after_receipt_admission(
            remote.store.test_db().path(),
            None,
        );
        assert!(
            error.to_string().contains("restore is in progress"),
            "{error:#}"
        );
        assert_eq!(coverage_gap_persisted_mark(&d.store).await, before);
        let status = d.status(4_001).await;
        assert_eq!(status.reconciliation_reason.as_deref(), Some("first_gap"));
        assert!(status.reconciliation_needed);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_cleanup_lookup_takes_the_writer_lock_only_to_queue_a_check() {
    // (case backfill finished, lookup time, expected immediate BEGINs)
    for (backfill_done, now_ms, queues_check, begins_expected) in [
        (false, 3_001, false, 0),
        (true, 400_000, false, 0),
        (false, 400_000, true, 1),
    ] {
        let d = Dir::completed().await;
        d.member_write(&[&format!(
            "UPDATE guild_member_seed SET case_backfill_done={} WHERE guild_id=10",
            i32::from(backfill_done)
        )])
        .await;
        d.join(91, Some(500), 1_000).await;
        d.depart(91, 3_000).await;
        let (fixture, remote) = d.remote_delayed().await;
        let begins = fixture.immediate_begins();
        let candidate = remote.next_cleanup(now_ms).await;
        assert_eq!(
            candidate.is_some(),
            backfill_done && now_ms > 3_001,
            "a ban lookup is returned for the caller to verify"
        );
        assert_eq!(
            fixture.immediate_begins() - begins,
            begins_expected,
            "backfill_done={backfill_done} now_ms={now_ms}"
        );
        assert_eq!(d.next_check(now_ms).await.is_some(), queues_check);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_returns_rate_limit_before_begin_without_backoff() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::completed().await;
    let (fixture, remote) = d.remote_delayed().await;
    fixture.fail_next_meta_probe();
    let begins = fixture.immediate_begins();
    let error = tokio::time::timeout(
        Duration::from_secs(1),
        remote.try_mark_gap(CoverageGap::Observed("gateway_gap"), 3_000),
    )
    .await
    .expect("a 429 must return instead of backing off inside the mark")
    .unwrap_err();
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("429"),
        "rate limit must surface to the caller: {rendered}"
    );
    assert_eq!(
        fixture.immediate_begins(),
        begins,
        "receipt admission must fail before BEGIN IMMEDIATE"
    );
    assert!(!d.status(3_001).await.reconciliation_needed);
    remote.mark_observed_gap("gateway_gap", 3_000).await;
    let status = d.status(3_002).await;
    assert!(status.reconciliation_needed);
    assert_eq!(status.reconciliation_reason.as_deref(), Some("gateway_gap"));
}

#[tokio::test]
async fn coverage_gap_mark_rolls_back_mid_batch_and_retries() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::completed().await;
    d.exec_batch(
        "CREATE TRIGGER coverage_gap_fail BEFORE INSERT ON guild_member_audit_recovery BEGIN SELECT RAISE(ABORT, 'injected mark failure'); END",
    )
    .await;
    let error = d
        .try_mark_gap(CoverageGap::Observed("gateway_gap"), 3_000)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("injected mark failure"),
        "{error:#}"
    );
    assert!(!d.status(3_001).await.reconciliation_needed);
    d.exec_batch("DROP TRIGGER coverage_gap_fail").await;
    d.mark_observed_gap("gateway_gap", 3_000).await;
    let status = d.status(3_002).await;
    assert!(status.reconciliation_needed);
    assert_eq!(status.reconciliation_reason.as_deref(), Some("gateway_gap"));
    assert_eq!(status.audit_recovery_status.as_deref(), Some("queued"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_racing_sync_completion_preserves_newer_gap() {
    use parking_lot::Mutex;
    use std::sync::{Arc, mpsc};

    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    for mark_first in [false, true] {
        let d = Dir::completed_backfilled().await;
        d.mark_observed_gap("first_gap", 3_000).await;
        d.action(MemberSyncAction::Reconcile, "reconcile", 3_001)
            .await;
        // Advance through the real page owner, stopping at the final unban page.
        for (index, phase) in [
            MemberSyncPhase::Members,
            MemberSyncPhase::Bans,
            MemberSyncPhase::Verify,
            MemberSyncPhase::Audit,
        ]
        .into_iter()
        .enumerate()
        {
            d.commit_empty(phase, 3_001 + index as i64 * 15_001).await;
        }
        let now = 63_005;
        let claim = d.claim(now).await;
        assert_eq!(claim.cursor.as_deref(), Some("unban:"));
        let last_page = page(MemberSyncPhase::Audit, claim.cursor.clone(), true);

        // A separate pool confines the commit probe to the first writer. Hold
        // its SQLite transaction until the rival's DB worker checks out a
        // connection, so both commit orders run with overlapping calls and
        // without timing sleeps. The first writer already owns the write lock.
        let first = d.reopen();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered = Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = mpsc::channel();
        let release = Mutex::new(release_rx);
        first
            .store
            .test_db()
            .install_commit_lease_probe(Arc::new(move |commit| {
                if let Some(entered) = entered.lock().take() {
                    let _ = entered.send(());
                    release.lock().recv_timeout(Duration::from_secs(10))?;
                }
                commit()
            }));
        let reconcile_run = claim.run_id.clone();
        let first_claim = claim.clone();
        let first_page = last_page.clone();
        let writer = tokio::spawn(async move {
            if mark_first {
                first
                    .try_mark_gap(CoverageGap::Observed("newer_gap"), now + 1)
                    .await
            } else {
                first
                    .try_commit(first_claim, first_page, now + 1)
                    .await
                    .map(|_| ())
            }
        });
        tokio::time::timeout(Duration::from_secs(10), entered_rx)
            .await
            .unwrap()
            .unwrap();
        let rival = async {
            if mark_first {
                d.try_commit(claim, last_page, now + 2).await.map(|_| ())
            } else {
                d.try_mark_gap(CoverageGap::Observed("newer_gap"), now + 2)
                    .await
            }
        };
        tokio::pin!(rival);
        let idle_before = d.store.test_db().connections.idle.lock().len();
        assert!(idle_before > 0);
        let rival_entered = async {
            while d.store.test_db().connections.idle.lock().len() == idle_before {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            biased;
            result = &mut rival => panic!("rival finished before writer release (mark_first={mark_first}): {result:?}"),
            entered = tokio::time::timeout(Duration::from_secs(10), rival_entered) => {
                entered.expect("rival must check out a connection while the first writer is held");
            },
        }
        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();
        let result = rival.await;
        if mark_first {
            assert!(
                is_sync_err(&result.unwrap_err(), |e| matches!(
                    e,
                    MemberSyncError::Stale
                )),
                "the old page claim must be stale"
            );
            // Reclaim after the old lease expires; completion of that same run
            // still must not clear the generation recorded by the newer mark.
            let retry_at = now + 90_001;
            let retry = d.claim(retry_at).await;
            assert_eq!(retry.run_id, reconcile_run);
            d.commit(
                retry.clone(),
                page(MemberSyncPhase::Audit, retry.cursor, true),
                retry_at + 1,
            )
            .await;
        } else {
            result.unwrap();
        }
        let status = d.status(now + 90_003).await;
        assert_eq!(status.status, "complete");
        assert_eq!(status.initial_completed_at, Some(2_000));
        assert!(status.reconciliation_needed, "mark_first={mark_first}");
        assert_eq!(status.reconciliation_reason.as_deref(), Some("newer_gap"));
        let generation: i64 = d
            .query_one("SELECT gap_generation FROM guild_member_seed WHERE guild_id=10")
            .await;
        assert_eq!(generation, 2, "each mark must commit exactly once");
    }
}

#[tokio::test]
async fn coverage_gap_mark_batches_writes_for_remote_transport() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let probe = std::sync::Arc::new(crate::db_compat::StartupProbe::default());
    let mut d = Dir::with_probe(&probe).await;
    complete_for_checks(&d.store, &d.scope).await;
    crate::db::test_mark_connection_pool_remote(d.bound.store.test_db_mut());
    let queries = probe.queries();
    d.mark_observed_gap("gateway_gap", 122_000).await;
    let used = probe.queries() - queries;
    assert!(
        used > 0,
        "coverage-gap mark must observe remote facade calls"
    );
    assert_eq!(
        used, 12,
        "coverage-gap mark facade calls (combined identity+scope check, revision snapshot, meta probe, write tx, bounded batch, commit)"
    );
    let status = d.status(122_001).await;
    assert!(status.reconciliation_needed);
    assert_eq!(status.reconciliation_reason.as_deref(), Some("gateway_gap"));
}

#[tokio::test]
async fn coverage_gap_mark_skips_audit_recovery_until_initial_completion() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::init().await;
    d.mark_observed_gap("gateway_gap", 3_000).await;
    assert!(
        d.query_opt::<i64>("SELECT bot_id FROM guild_member_audit_recovery WHERE guild_id=10")
            .await
            .is_none()
    );
    assert!(d.status(3_001).await.reconciliation_needed);
}

#[tokio::test]
async fn coverage_gap_mark_rejects_membership_closed_after_scope_check() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::completed().await;
    let close_target = d.bound.clone();
    super::super::member_directory::test_set_coverage_gap_after_scope_verify(
        d.store.test_db().path(),
        Some(Box::new(move || {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.block_on(close_target.close());
            }
        })),
    );
    let error = d
        .try_mark_gap(CoverageGap::Observed("gateway_gap"), 122_000)
        .await
        .unwrap_err();
    super::super::member_directory::test_set_coverage_gap_after_scope_verify(
        d.store.test_db().path(),
        None,
    );
    assert!(error.is::<TenantDataError>());
    let reconciliation_needed: bool = d
        .query_opt("SELECT reconciliation_needed FROM guild_member_seed WHERE guild_id=10")
        .await
        .unwrap();
    assert!(!reconciliation_needed);
}

#[tokio::test]
async fn coverage_gap_mark_rejects_concurrent_revision_bump() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    for (bump_sql, expected_needed, expected_reason) in [
        (
            "UPDATE guild_member_seed SET directory_revision=directory_revision+1 WHERE guild_id=10",
            false,
            None,
        ),
        (
            "UPDATE guild_member_seed SET directory_revision=directory_revision+1,reconciliation_needed=1,reconciliation_reason='foreign_gap' WHERE guild_id=10",
            true,
            Some("foreign_gap"),
        ),
    ] {
        let d = Dir::completed().await;
        let bump_target = d.bound.clone();
        super::super::member_directory::test_set_coverage_gap_after_revision_snapshot(
            d.store.test_db().path(),
            Some(Box::new(move || {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.block_on(bump_target.member_write(&[bump_sql]));
                }
            })),
        );
        let error = d
            .try_mark_gap(CoverageGap::Observed("gateway_gap"), 122_000)
            .await
            .unwrap_err();
        super::super::member_directory::test_set_coverage_gap_after_revision_snapshot(
            d.store.test_db().path(),
            None,
        );
        assert!(error.is::<TenantDataError>());
        let (needed, reason): (bool, Option<String>) = d
            .store
            .test_db()
            .with_conn(|conn| {
                let tx = conn.transaction_primary_snapshot()?;
                let row = tx.query_row(
                    "SELECT reconciliation_needed,reconciliation_reason FROM guild_member_seed WHERE guild_id=10",
                    (),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                tx.finish_read()?;
                Ok(row)
            })
            .await
            .unwrap();
        assert_eq!(
            (needed, reason.as_deref()),
            (expected_needed, expected_reason)
        );
    }
}

#[tokio::test]
async fn coverage_gap_mark_validation_and_idempotency() {
    let _hook_lock = super::super::member_directory::test_coverage_gap_hook_lock().await;
    let d = Dir::completed().await;

    // 1) NUL byte in reason is rejected before writing.
    let nul_err = d
        .try_mark_gap(CoverageGap::Observed("gap\0reason"), 122_000)
        .await
        .unwrap_err();
    assert!(nul_err.is::<MemberSyncError>());

    // 2) Closed membership is rejected and creates no audit recovery row.
    d.close().await;
    let closed_err = d
        .try_mark_gap(CoverageGap::Observed("gateway_gap"), 122_000)
        .await
        .unwrap_err();
    assert!(closed_err.is::<TenantDataError>());
    assert!(
        d.query_opt::<i64>("SELECT bot_id FROM guild_member_audit_recovery WHERE guild_id=10")
            .await
            .is_none()
    );

    // 3) Repeated gap marks are idempotent and advance generation/reason.
    let d = Dir::completed().await;
    d.mark_observed_gap("first_gap", 3_000).await;
    d.mark_observed_gap("second_gap", 4_000).await;
    let generation: i64 = d
        .query_opt("SELECT gap_generation FROM guild_member_seed WHERE guild_id=10")
        .await
        .unwrap();
    assert_eq!(generation, 2);
    assert_eq!(
        d.status(4_001).await.reconciliation_reason.as_deref(),
        Some("second_gap")
    );
}

#[tokio::test]
async fn member_page_statements_scale_by_batch_not_by_member() {
    for members in [10_usize, 1_000] {
        let (_f, store, scope) = ready_guild(QUERY_COUNT_GUILD).await;
        store
            .initialize_member_directory(scope.clone(), 42, 1_000)
            .await
            .unwrap();
        let imported: Vec<_> = (1..=members as i64)
            .map(|user_id| observed(user_id, Some(500), 2_000))
            .collect();
        let (import_queries, now_ms, import_status) =
            commit_roster(&store, &scope, &imported, 2_000).await;
        assert_eq!(import_status.inserted, members as i64);
        assert_member_statement_bound("import", members as u64, import_queries);
        if members == 10 {
            // One fresh batch sends its lookup and only the stay, rejoin-note
            // and directory inserts; statements selecting no rows are not sent
            // or counted. The rest is the claim and page bookkeeping.
            assert_eq!(import_queries, 11, "one fresh batch");
        }

        let refreshed: Vec<_> = (1..=members as i64)
            .map(|user_id| observed(user_id, Some(500), 100_000 + user_id))
            .collect();
        let (refresh_queries, _, refresh_status) =
            commit_roster(&store, &scope, &refreshed, now_ms).await;
        assert_eq!(refresh_status.unchanged, members as i64);
        assert_member_statement_bound("refresh", members as u64, refresh_queries);
        let first = store.get_member(scope.clone(), 1).await.unwrap().unwrap();
        let last = store
            .get_member(scope, members as i64)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.observed_at_ms, 100_001);
        assert_eq!(last.observed_at_ms, 100_000 + members as i64);
        assert_eq!((first.revision, last.revision), (1, 1));
    }
}

/// One member page committed through a remote store: Hrana requests and the
/// data statements the commit sent.
async fn remote_member_page(
    fixture: &HranaFixture,
    remote: &Bound,
    members: Vec<MemberObservation>,
    now_ms: i64,
) -> (usize, Vec<String>, MemberSyncStatus) {
    let claim = remote.claim(now_ms).await;
    let mut page = page(MemberSyncPhase::Members, claim.cursor.clone(), false);
    page.next_cursor = Some(format!("{}", members.last().unwrap().user_id));
    page.members = members;
    fixture.take_statements();
    let before = fixture.requests();
    let status = remote.commit(claim, page, now_ms).await;
    (
        fixture.requests() - before,
        fixture.take_data_statements(),
        status,
    )
}

#[tokio::test]
async fn remote_member_pages_send_only_statements_that_select_rows() {
    const MEMBERS: i64 = 64;
    let d = Dir::init().await;
    // A 20 ms modeled round trip charges latency per request without sleeping.
    let elapsed = std::sync::Arc::new(parking_lot::Mutex::new(Duration::ZERO));
    let (fixture, db) = HranaFixture::modeled_latency_database(
        &d.f.store_path,
        Duration::from_millis(20),
        Duration::from_secs(30),
        elapsed.clone(),
    )
    .await;
    let remote = Bound {
        store: GuildDataStore::from_parts_for_test(db, d.store.expected.clone(), None),
        scope: d.scope.clone(),
    };
    let named = |user_id: i64, observed_at_ms: i64, name: &str| MemberObservation {
        username: Some(Some(format!("{name}{user_id}"))),
        ..observed(user_id, Some(500), observed_at_ms)
    };

    let fresh = (1..=MEMBERS).map(|id| named(id, 2_000, "user")).collect();
    let (fresh_requests, fresh_sql, status) =
        remote_member_page(&fixture, &remote, fresh, 2_000).await;
    assert_eq!(status.inserted, MEMBERS);
    let refresh = (1..=MEMBERS)
        .map(|id| named(id, 30_000 + id, "user"))
        .collect();
    let (refresh_requests, refresh_sql, status) =
        remote_member_page(&fixture, &remote, refresh, 30_000).await;
    assert_eq!(status.unchanged, MEMBERS);
    let renamed = (1..=MEMBERS)
        .map(|id| named(id, 60_000 + id, "renamed"))
        .collect();
    let (rename_requests, rename_sql, status) =
        remote_member_page(&fixture, &remote, renamed, 60_000).await;
    assert_eq!(status.updated, MEMBERS);
    // Four 16-member write batches per page. Before statements that select no
    // rows were skipped, fresh and rename pages each took 147 requests.
    assert_eq!(
        (fresh_requests, refresh_requests, rename_requests),
        (91, 87, 83),
        "modeled provider time {:?}",
        *elapsed.lock()
    );
    let sent = |statements: &[String], prefix: &str| {
        statements
            .iter()
            .filter(|sql| sql.starts_with(prefix))
            .count()
    };
    for (prefix, fresh, rename) in [
        ("DELETE FROM guild_member_pending_rejoin_notes", 0, 0),
        ("UPDATE guild_member_stays SET ended_unknown", 0, 0),
        ("INSERT INTO guild_member_state_observations", 0, 0),
        ("INSERT INTO guild_member_stays", 4, 0),
        ("INSERT INTO guild_member_pending_rejoin_notes", 4, 0),
        ("UPDATE guild_member_stays SET joined_at_ms", 0, 0),
        ("INSERT INTO guild_member_directory", 4, 4),
        ("UPDATE guild_member_directory SET is_banned=0", 0, 0),
        ("INSERT INTO guild_member_target_checks", 0, 0),
    ] {
        assert_eq!(sent(&fresh_sql, prefix), fresh, "fresh {prefix}");
        assert_eq!(sent(&rename_sql, prefix), rename, "rename {prefix}");
    }
    assert_eq!(sent(&refresh_sql, "INSERT INTO guild_member_directory"), 0);
    assert_eq!(
        d.member(MEMBERS).await.username.as_deref(),
        Some("renamed64")
    );
}

#[tokio::test]
async fn cleanup_candidate_plan_uses_the_existing_scoped_index() {
    let d = Dir::ready().await;
    let scope = d.scope.clone();
    d.store
        .test_db()
        .with_conn(move |conn| {
            crate::db::tests::assert_index_plan(
                conn,
                super::super::member_directory::MEMBER_CLEANUP_CANDIDATE_SQL,
                params![
                    scope.guild_id(),
                    scope.enrollment.id.as_str(),
                    1_000_000,
                    1,
                    0
                ],
                false,
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn member_case_entries_skips_deleted_rows_before_limit() {
    const SUBJECT: i64 = 88;
    let d = Dir::init().await;
    d.backfill().await;
    let mut ids = Vec::new();
    for index in 0..12 {
        let (id, _) = d
            .record_app_case(
                CaseAction::Kick,
                CaseOutcome::Succeeded,
                SUBJECT,
                20_000 - index,
                Some(&format!("live-{index}")),
            )
            .await;
        ids.push(id);
    }
    for removed in &ids[0..4] {
        d.store
            .remove_case(d.scope.clone(), removed.clone())
            .await
            .unwrap();
    }
    let (entries, truncated) = d.case_entries(SUBJECT, 8).await.unwrap();
    assert!(!truncated);
    assert_eq!(entries.len(), 8);
    assert_eq!(entries[0].reason.as_deref(), Some("live-4"));
    assert_eq!(entries[7].reason.as_deref(), Some("live-11"));
}

fn assert_case_lookup_plan(conn: &Connection, scope: &GuildDataScope, subject: i64) -> Result<()> {
    let sql = GuildDataStore::member_case_entries_lookup_sql();
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let plan = stmt
        .query_map(
            params![
                scope.guild_id(),
                scope.enrollment.id.as_str(),
                subject,
                9_i64,
                CaseLimits::default().max_record_bytes as i64
            ],
            |row| Ok(row.get::<String>(3)?),
        )?
        .collect::<Result<Vec<_>>>()?;
    assert!(
        plan.iter().any(|line| {
            line.contains("guild_member_cases_user")
                && line.contains("guild_id=?")
                && line.contains("user_id=?")
        }),
        "case index lookup must be scoped to the member: {plan:?}"
    );
    assert!(
        !plan.iter().any(|line| {
            line.contains("SCAN i") || line.contains("SCAN guild_member_case_index")
        }),
        "case lookup must not scan the member case index: {plan:?}"
    );
    assert!(
        !plan.iter().any(|line| line.contains("TEMP B-TREE")),
        "case lookup must not sort the full history: {plan:?}"
    );
    Ok(())
}

#[tokio::test]
async fn member_case_entries_lookups_are_index_bounded() {
    const SUBJECT: i64 = 77;
    for backfilled in [true, false] {
        let d = Dir::init().await;
        if backfilled {
            d.backfill().await;
        }
        let base_ts = if backfilled { 2_000_000 } else { 3_000_000 };
        for index in 0..25 {
            d.record_app_case(
                CaseAction::Kick,
                CaseOutcome::Succeeded,
                SUBJECT,
                base_ts - index,
                None,
            )
            .await;
        }
        let (entries, truncated) = if backfilled {
            d.case_entries(SUBJECT, 8).await.unwrap()
        } else {
            d.store
                .member_subject_case_entries(d.scope.clone(), SUBJECT, 8)
                .await
                .unwrap()
        };
        assert!(truncated);
        assert_eq!(entries.len(), 8);
        if backfilled {
            assert_eq!(entries[0].occurred_at_ms, Some(2_000_000));
        }
        let scope = d.scope.clone();
        d.store
            .test_db()
            .with_conn(move |conn| assert_case_lookup_plan(conn, &scope, SUBJECT))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn member_case_entries_reports_stale_until_backfill_completes() {
    let d = Dir::init().await;
    // 1) Empty index for subject 88 while backfill is pending.
    d.record_app_case(
        CaseAction::Ban,
        CaseOutcome::Succeeded,
        88,
        3_000,
        Some("legacy"),
    )
    .await;
    // 2) Nonempty partial index for subject 77 (one row removed from index).
    for (at, reason) in [(900, "older"), (950, "newer")] {
        d.record_app_case(
            CaseAction::Ban,
            CaseOutcome::Succeeded,
            77,
            at,
            Some(reason),
        )
        .await;
    }
    let older_case_id: String = d
        .query_one(&format!(
            "SELECT case_id FROM guild_member_case_index WHERE guild_id=10 AND enrollment_id='{ENROLLMENT_A}' AND user_id=77 ORDER BY occurred_at_ms ASC LIMIT 1"
        ))
        .await;
    d.exec_batch(&format!(
        "DELETE FROM guild_member_case_index WHERE guild_id=10 AND enrollment_id='{ENROLLMENT_A}' AND user_id=88;
         DELETE FROM guild_member_case_index WHERE guild_id=10 AND enrollment_id='{ENROLLMENT_A}' AND user_id=77 AND case_id='{older_case_id}';
         UPDATE guild_member_seed SET case_backfill_done=0, case_backfill_after='' WHERE guild_id=10 AND enrollment_id='{ENROLLMENT_A}';"
    ))
    .await;
    for subject in [88, 77] {
        let err = d.case_entries(subject, 8).await.unwrap_err();
        assert!(
            is_sync_err(&err, |e| matches!(e, MemberSyncError::Stale)),
            "subject {subject} must report Stale while backfill is pending: {err:#}"
        );
    }
    d.backfill().await;
    let (entries, _) = d.case_entries(77, 8).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].occurred_at_ms, Some(950));
}

#[tokio::test]
async fn member_case_entries_enforces_read_budget() {
    let d = Dir::init().await;
    d.backfill().await;

    // 1) Huge payload written under an expanded policy limit fails default reads.
    let write_limits = CaseLimits {
        max_record_bytes: 1_048_576,
        ..CaseLimits::default()
    };
    let case_id = CaseId::new();
    d.store
        .record_case(
            d.scope.clone(),
            case_id.clone(),
            app_case_data(CaseAction::Ban, 77, 6_000, Some("x".repeat(262_144))),
            write_limits,
        )
        .await
        .unwrap();
    assert!(
        d.store
            .case(d.scope.clone(), case_id, CaseLimits::default())
            .await
            .is_err()
    );
    let err = d.case_entries(77, 8).await.unwrap_err();
    assert!(
        err.downcast_ref::<CaseError>()
            .is_some_and(|e| matches!(e, CaseError::Limit)),
        "userinfo case lookup must reject payloads beyond the default read budget: {err:#}"
    );

    // 2) Normal case fails when the caller specifies a tiny per-record budget.
    d.record_app_case(
        CaseAction::Kick,
        CaseOutcome::Succeeded,
        55,
        4_000,
        Some("budgeted read"),
    )
    .await;
    let tiny = CaseLimits {
        max_record_bytes: 1,
        ..CaseLimits::default()
    };
    let err = d
        .store
        .member_case_entries(d.scope.clone(), 55, 8, tiny)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<CaseError>()
            .is_some_and(|e| matches!(e, CaseError::Limit)),
        "indexed case rows must honor the per-record read budget: {err:#}"
    );
}

#[tokio::test]
async fn member_case_entries_index_gap_is_limited_to_the_recent_window() {
    const SUBJECT: i64 = 66;
    let d = Dir::init().await;
    d.backfill().await;
    for index in 0..10 {
        d.record_app_case(
            CaseAction::Kick,
            CaseOutcome::Succeeded,
            SUBJECT,
            10_000 - index,
            Some(&format!("kept-{index}")),
        )
        .await;
    }
    d.exec_batch(&format!(
        "INSERT INTO guild_member_case_index(guild_id,enrollment_id,user_id,case_id,action_kind,occurred_at_ms) VALUES(10,'{ENROLLMENT_A}',{SUBJECT},'missing-old','kick',1)"
    ))
    .await;
    let (entries, truncated) = d.case_entries(SUBJECT, 8).await.unwrap();
    assert!(truncated);
    assert_eq!(entries.len(), 8);
    assert_eq!(entries[0].occurred_at_ms, Some(10_000));
    let plan_scope = d.scope.clone();
    d.store
        .test_db()
        .with_conn(move |conn| {
            conn.execute_bounded(
                "INSERT INTO guild_member_case_index(guild_id,enrollment_id,user_id,case_id,action_kind,occurred_at_ms) VALUES(10,?1,?2,'missing-new','kick',50000)",
                params![plan_scope.enrollment.id.as_str(), SUBJECT],
                65_536,
            )?;
            let sql = GuildDataStore::member_case_entries_index_gap_sql();
            assert!(
                sql.contains("LIMIT ?4"),
                "orphan check must stop after the recent window"
            );
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let plan = stmt
                .query_map(
                    params![plan_scope.guild_id(), plan_scope.enrollment.id.as_str(), SUBJECT, 9_i64],
                    |row| Ok(row.get::<String>(3)?),
                )?
                .collect::<Result<Vec<_>>>()?;
            assert!(
                plan.iter().any(|line| {
                    line.contains("guild_member_cases_user") && line.contains("user_id=?")
                }),
                "orphan check must use the member case index: {plan:?}"
            );
            assert!(
                plan.iter().any(|line| {
                    line.contains("sqlite_autoindex_guild_cases_1") && line.contains("case_id=?")
                }),
                "orphan check must probe cases by primary key: {plan:?}"
            );
            assert!(
                !plan.iter().any(|line| {
                    line.contains("SCAN guild_member_case_index")
                        || line.contains("SCAN i")
                        || line.contains("SCAN guild_cases")
                        || line.contains("SCAN c")
                }),
                "orphan check must not scan retained history: {plan:?}"
            );
            assert!(
                !plan.iter().any(|line| line.contains("TEMP B-TREE")),
                "orphan check must not sort full member history: {plan:?}"
            );
            Ok(())
        })
        .await
        .unwrap();
    let err = d.case_entries(SUBJECT, 8).await.unwrap_err();
    assert!(
        is_sync_err(&err, |e| matches!(e, MemberSyncError::Stale)),
        "an orphan in the recent window must fail closed, got {err:#}"
    );
}

#[tokio::test]
async fn member_case_entries_includes_live_trigger_and_audit_import_cases() {
    let d = Dir::completed().await;
    // 1) Live trigger indexes newly recorded case even before backfill.
    let case_id = CaseId::new();
    assert_eq!(
        d.record_case(
            case_id.clone(),
            app_case_data(CaseAction::Kick, 44, 8_000, None)
        )
        .await,
        RecordCase::Created(case_id)
    );
    let indexed: i64 = d
        .query_one(&format!(
            "SELECT COUNT(*) FROM guild_member_case_index WHERE guild_id=10 AND enrollment_id='{ENROLLMENT_A}' AND user_id=44"
        ))
        .await;
    assert_eq!(indexed, 1);

    // 2) After backfill, newly recorded app cases appear in member_case_entries.
    d.backfill().await;
    d.record_app_case(
        CaseAction::Kick,
        CaseOutcome::Succeeded,
        91,
        5_000,
        Some("after backfill"),
    )
    .await;
    let (entries, _) = d.case_entries(91, 8).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].occurred_at_ms, Some(5_000));

    // 3) After backfill, foreign audit imports also appear in member_case_entries.
    d.mark_observed_gap("gateway_gap", 3_000).await;
    let claim = d.claim_audit(3_000).await;
    d.commit_audit(
        claim,
        vec![audit_snap(
            501,
            97,
            Some(99),
            MemberAuditAction::Ban,
            12_000,
            Some("imported"),
        )],
        None,
        true,
        3_001,
    )
    .await;
    let (entries, _) = d.case_entries(97, 8).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].kind.as_str(), entries[0].occurred_at_ms),
        ("ban", Some(12_000))
    );
}

#[tokio::test]
async fn next_member_cleanup_candidate_refuses_target_check_write_while_guild_fenced() {
    let d = Dir::ready().await;
    let fenced = Bound {
        store: d.store.clone().with_core_write_fence(d.f.catalog.clone()),
        scope: d.scope.clone(),
    };
    fenced.init(1_000).await;
    fenced.join(85, Some(500), 1_000).await;
    fenced.depart(85, 1_100).await;

    let destination = StoreId::parse(&format!("{:032x}", 99u128)).unwrap();
    register_store(
        &d.f.catalog,
        destination.clone(),
        StorePolicy::Dedicated {
            guild_id: d.scope.guild_id(),
        },
    )
    .await
    .unwrap();
    let generation = format!("{:032x}", 100u128);
    fenced
        .store
        .publish_guild_write_fence(
            d.scope.guild_id(),
            2_000,
            &generation,
            destination.as_str(),
            &generation,
        )
        .await
        .unwrap();

    let error = fenced
        .store
        .next_member_cleanup_candidate(d.scope.clone(), 301_101)
        .await
        .unwrap_err();
    assert!(
        error.downcast_ref::<GuildWriteFenced>().is_some(),
        "expected GuildWriteFenced, got {error:#}"
    );
    assert!(
        fenced.next_check(301_101).await.is_none(),
        "fenced cleanup lookup must not queue a target check"
    );

    let guild_id = d.scope.guild_id();
    d.f.catalog
        .with_conn(move |conn| {
            conn.execute_bounded(
                "DELETE FROM guild_write_fences WHERE guild_id=?1",
                params![guild_id],
                65_536,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // Even after the core pre-check passes (simulating a fence published
    // between authorize_guild_write and BEGIN IMMEDIATE), guild_local_write_fence
    // must still block both ordinary writes and mark_coverage_gap under the guild
    // writer lock.
    let local_err = fenced
        .store
        .next_member_cleanup_candidate(d.scope.clone(), 301_101)
        .await
        .unwrap_err();
    assert!(
        local_err.downcast_ref::<GuildWriteFenced>().is_some(),
        "expected GuildWriteFenced from local fence, got {local_err:#}"
    );
    let gap_err = fenced
        .try_mark_gap(CoverageGap::Observed("fenced"), 301_101)
        .await
        .unwrap_err();
    assert!(
        gap_err.downcast_ref::<GuildWriteFenced>().is_some(),
        "expected GuildWriteFenced from mark_coverage_gap local fence, got {gap_err:#}"
    );
    let snap_err = fenced
        .store
        .observe_snapshot(
            d.scope.clone(),
            SnapshotObservation {
                channel_id: 50,
                message_id: 500,
                fields: SnapshotFields {
                    author_id: Some(85),
                    author_name: Some("user".into()),
                    content: Some("hello".into()),
                    content_truncated: false,
                    content_original_bytes: None,
                    attachments: Some(Vec::new()),
                    attachments_truncated: false,
                    attachments_omitted: None,
                },
                created_at_ms: 1_000,
                observed_at_ms: 1_000,
                edit_at_ms: None,
                coverage_epoch: 1,
            },
        )
        .await
        .unwrap_err();
    assert!(
        snap_err.downcast_ref::<GuildWriteFenced>().is_some(),
        "expected GuildWriteFenced from capture local fence, got {snap_err:#}"
    );

    fenced
        .exec_batch(&format!(
            "DELETE FROM guild_local_write_fence WHERE guild_id={guild_id}"
        ))
        .await;
    assert!(fenced.next_cleanup(301_101).await.is_none());
    let check = fenced
        .next_check(301_101)
        .await
        .expect("unfenced cleanup lookup queues the target check");
    assert_eq!(check.user_id, 85);
    assert_eq!(check.reason, "cleanup_before_initial_coverage");
}
