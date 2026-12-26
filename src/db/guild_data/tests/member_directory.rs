use super::bound_guild_fixture as ready;
use super::*;
use crate::db::write_budget::MemberSqlWrites;
use std::ops::Deref;

mod state_machine;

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

    async fn backfill(&self) {
        assert!(
            self.store
                .backfill_member_case_index(self.s(), 42, 100)
                .await
                .unwrap()
        );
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

    async fn history(&self, user: i64, limit: u32) -> MemberHistoryPage {
        self.store
            .member_history(self.s(), user, None, limit)
            .await
            .unwrap()
    }

    async fn list(&self, q: MemberQuery) -> MemberPage {
        self.store.list_members(self.s(), q).await.unwrap()
    }

    async fn close(&self) {
        self.store.close_membership(self.s()).await.unwrap();
    }

    async fn query_one(&self, sql: &str) -> i64 {
        let sql = sql.to_owned();
        self.store
            .test_db()
            .with_conn(move |conn| conn.query_row(&sql, (), |r| Ok(r.get(0)?)))
            .await
            .unwrap()
    }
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

#[tokio::test]
async fn shared_store_member_cleanup_and_erasure_preserve_the_other_guild() {
    let d = Dir::completed_backfilled().await;
    let other = Bound {
        store: d.store.clone(),
        scope: scope(&d.f, &d.store, &d.store.expected, 20).await,
    };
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

#[tokio::test]
async fn member_page_statements_scale_by_batch_not_by_member() {
    for members in [10_usize, 1_000] {
        let f = Fixture::new();
        let (reg, store) = f.shared_store().await;
        let scope = scope(&f, &store, &reg, QUERY_COUNT_GUILD).await;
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
