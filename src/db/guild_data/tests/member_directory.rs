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

    async fn query_one(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.store
            .test_db()
            .with_conn(move |conn| conn.query_row(&sql, (), |r| Ok(r.get(0)?)))
            .await
            .unwrap()
    }

    async fn stay_count(&self, user: i64) -> i64 {
        self.query_one(&format!(
            "SELECT COUNT(*) FROM guild_member_stays WHERE guild_id=10 AND user_id={user}"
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

fn is_sync_err(err: &anyhow::Error, pred: impl FnOnce(&MemberSyncError) -> bool) -> bool {
    err.downcast_ref::<MemberSyncError>().is_some_and(pred)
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
async fn coverage_gap_mark_requires_the_replacement_epoch_over_http() {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coverage_gap_mark_returns_rate_limit_before_begin_without_backoff() {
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
