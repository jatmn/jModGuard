//! Randomized live-directory model: Discord truth, prompt and late Gateway
//! deliveries, targeted checks, pending bans and cleanup against an oracle.

use super::*;
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::collections::BTreeMap;

const USERS: i64 = 6;
/// One clock jump makes every cleanup deadline and ban-attempt retry due.
const GRACE_MS: i64 = if MEMBER_CLEANUP_GRACE_MS > PENDING_BAN_RETRY_MS {
    MEMBER_CLEANUP_GRACE_MS
} else {
    PENDING_BAN_RETRY_MS
};
const ATTEMPT: &str = "cccccccccccccccccccccccccccccccc";

/// The fields a directory reader can see for one user.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    current: bool,
    banned: bool,
    history: bool,
    joined: Option<i64>,
    departed: Option<i64>,
    username: Option<String>,
}

impl Row {
    fn of(profile: &MemberProfile) -> Self {
        Self {
            current: profile.is_current,
            banned: profile.is_banned,
            history: profile.ever_banned,
            joined: profile.joined_at_ms,
            departed: profile.departed_at_ms,
            username: profile.username.clone(),
        }
    }

    fn matches(&self, status: MemberStatusFilter) -> bool {
        match status {
            MemberStatusFilter::Current => self.current,
            MemberStatusFilter::Banned => self.banned,
            MemberStatusFilter::PreviouslyBanned => self.history && !self.banned,
            MemberStatusFilter::All => true,
        }
    }
}

#[derive(Default, Debug)]
struct User {
    // Discord truth.
    joined: Option<i64>,
    banned: bool,
    rename: u32,
    tokens: Vec<i64>,
    bans: Vec<i64>,
    // Directory oracle.
    row: Option<Row>,
    /// The open stay came from an existing row, so a tokenless remove is ambiguous.
    rejoin_stay: bool,
    /// Remove time captured by a queued ambiguous-departure check.
    leave: Option<i64>,
    /// An uncertain ban attempt still fences cleanup.
    attempt: Option<i64>,
}

impl User {
    fn name(&self, id: i64) -> String {
        format!("user-{id}-{}", self.rename)
    }

    fn eligible_for_cleanup(&self) -> bool {
        self.row
            .as_ref()
            .is_some_and(|row| !row.current && !row.banned && !row.history)
            && self.joined.is_none()
            && self.attempt.is_none()
    }
}

#[derive(Debug, Clone, Copy)]
enum Fresh {
    Join,
    Rename,
    Leave,
    Ban,
    Unban,
}

struct World {
    store: GuildDataStore,
    scope: GuildDataScope,
    rng: StdRng,
    now: i64,
    users: BTreeMap<i64, User>,
}

impl World {
    fn tick(&mut self) -> i64 {
        self.now += self.rng.random_range(1..=40);
        self.now
    }

    fn user(&mut self, id: i64) -> &mut User {
        self.users.get_mut(&id).unwrap()
    }

    fn observation(&self, id: i64, joined: i64, is_join: bool) -> MemberObservation {
        MemberObservation {
            username: Some(Some(self.users[&id].name(id))),
            is_join,
            ..observed(id, Some(joined), self.now)
        }
    }

    /// Pick a Discord change for this user. Bans are rare so ordinary
    /// departures, which never had ban history, reach cleanup.
    fn pick_fresh(&mut self, id: i64) -> Fresh {
        let user = &self.users[&id];
        let toggle = if user.banned {
            Fresh::Unban
        } else {
            Fresh::Ban
        };
        let choices: &[Fresh] = match (user.joined, user.banned) {
            (Some(_), _) => &[Fresh::Rename, Fresh::Leave],
            (None, false) => &[Fresh::Join],
            (None, true) => return Fresh::Unban,
        };
        if self.rng.random_bool(0.05) {
            toggle
        } else {
            choices[self.rng.random_range(0..choices.len())]
        }
    }

    /// Deliver one Discord change promptly and in order.
    async fn fresh(&mut self, id: i64, event: Fresh) {
        let now = self.tick();
        let scope = self.scope.clone();
        match event {
            Fresh::Join => {
                let obs = self.observation(id, now, true);
                self.store.observe_member(scope, obs).await.unwrap();
                let name = self.users[&id].name(id);
                let user = self.user(id);
                user.joined = Some(now);
                user.tokens.push(now);
                user.rejoin_stay = user.row.is_some();
                user.leave = None;
                let history = user.row.as_ref().is_some_and(|row| row.history);
                user.row = Some(Row {
                    current: true,
                    banned: false,
                    history,
                    joined: Some(now),
                    departed: None,
                    username: Some(name),
                });
            }
            Fresh::Rename => {
                let token = self.users[&id].joined.unwrap();
                self.user(id).rename += 1;
                let obs = self.observation(id, token, false);
                self.store.observe_member(scope, obs).await.unwrap();
                let name = self.users[&id].name(id);
                self.user(id).row.as_mut().unwrap().username = Some(name);
            }
            Fresh::Leave => {
                self.user(id).joined = None;
                self.remove(id, now).await;
            }
            Fresh::Ban => {
                let name = self.users[&id].name(id);
                self.store
                    .observe_ban_with_identity(scope, id, now, name.clone(), None)
                    .await
                    .unwrap();
                let user = self.user(id);
                let was_member = user.joined.take().is_some();
                user.banned = true;
                user.bans.push(now);
                user.attempt = None;
                user.leave = None;
                let row = user.row.get_or_insert(Row {
                    current: false,
                    banned: true,
                    history: true,
                    joined: None,
                    departed: None,
                    username: Some(name.clone()),
                });
                if row.current {
                    row.departed = None;
                }
                row.current = false;
                row.banned = true;
                row.history = true;
                row.username = Some(name);
                if was_member {
                    // Discord removes a banned member; the remove follows the ban.
                    let removed = self.tick();
                    self.remove(id, removed).await;
                }
            }
            Fresh::Unban => {
                self.store.observe_unban(scope, id, now).await.unwrap();
                let user = self.user(id);
                user.banned = false;
                user.bans.push(now);
                user.leave = None;
                let row = user.row.as_mut().unwrap();
                row.banned = false;
                row.history = true;
            }
        }
    }

    /// A Gateway remove, with or without the cached join token.
    async fn remove(&mut self, id: i64, at: i64) {
        let user = &self.users[&id];
        let token = user.row.as_ref().unwrap().joined;
        let cached = self.rng.random_bool(0.5).then_some(token).flatten();
        let ambiguous = cached.is_none() && user.rejoin_stay;
        let decision = self
            .store
            .depart_member_checked(self.scope.clone(), id, at, cached)
            .await
            .unwrap();
        let user = self.user(id);
        if ambiguous {
            assert!(matches!(
                decision,
                MemberDepartureDecision::NeedsVerification
            ));
            user.leave = Some(at);
        } else {
            assert!(matches!(
                decision,
                MemberDepartureDecision::Applied(Some(_))
            ));
            let row = user.row.as_mut().unwrap();
            row.current = false;
            row.departed = Some(at);
        }
    }

    /// Redeliver a payload from an earlier stay. It must not change the row.
    async fn stale_member(&mut self, id: i64) -> bool {
        let user = &self.users[&id];
        let in_guild = user.joined.is_some();
        let tokens: Vec<i64> = user
            .tokens
            .iter()
            .copied()
            .filter(|token| user.joined.is_none_or(|current| *token < current))
            .collect();
        // A same-stay payload after a pending tokenless remove is presence evidence.
        if tokens.is_empty() || user.leave.is_some() {
            return false;
        }
        let token = tokens[self.rng.random_range(0..tokens.len())];
        let now = self.tick();
        let observed_at = if self.rng.random() { now } else { token };
        // A payload for a newer current stay owns the row's names, so an old
        // payload's names must not replace them. A departed row has no such
        // owner; there the old payload carries no names.
        let username = in_guild.then(|| Some(format!("old-{id}-{token}")));
        let obs = MemberObservation {
            username,
            is_join: self.rng.random(),
            ..observed(id, Some(token), observed_at)
        };
        self.store
            .observe_member(self.scope.clone(), obs)
            .await
            .unwrap();
        true
    }

    /// Redeliver an older ban or unban event. Its time is older than the saved state.
    async fn stale_ban(&mut self, id: i64) -> bool {
        let bans = &self.users[&id].bans;
        if bans.len() < 2 {
            return false;
        }
        let index = self.rng.random_range(0..bans.len() - 1);
        let at = bans[index];
        // Events alternate ban, unban, ban, ... from the first ban.
        let banned = index % 2 == 0;
        let name = self.users[&id].name(id);
        let scope = self.scope.clone();
        self.tick();
        if banned {
            self.store
                .observe_ban_with_identity(scope, id, at, name, None)
                .await
                .unwrap();
        } else {
            self.store.observe_unban(scope, id, at).await.unwrap();
        }
        true
    }

    fn verification(&self, check: &MemberTargetCheck) -> MemberVerification {
        let id = check.user_id;
        let user = &self.users[&id];
        match check.kind {
            MemberVerifyKind::Member => member_verification(
                check,
                user.joined.map(|token| MemberObservation {
                    username: Some(Some(user.name(id))),
                    ..observed(id, Some(token), self.now)
                }),
            ),
            MemberVerifyKind::Ban => MemberVerification {
                user_id: id,
                revision: check.revision,
                kind: MemberVerifyKind::Ban,
                present: user.banned,
                member: None,
                ban: user.banned.then(|| MemberBanSnapshot {
                    user_id: id,
                    username: Some(user.name(id)),
                    global_name: None,
                    reason: None,
                }),
            },
        }
    }

    /// Answer the next targeted check with Discord's state when it was fetched.
    /// A racing change for that user must make the answer stale.
    async fn target_check(&mut self, race: bool) -> bool {
        let now = self.tick();
        let Some(check) = self
            .store
            .next_member_target_check(self.scope.clone(), now)
            .await
            .unwrap()
        else {
            return false;
        };
        let id = check.user_id;
        let answer = self.verification(&check);
        let leave_before = self.users[&id].leave;
        if race {
            let event = self.pick_fresh(id);
            eprintln!("  race {event:?} before settling {check:?}");
            self.fresh(id, event).await;
        }
        // A racing tokenless remove queues its own member check in this slot.
        let replaced = check.kind == MemberVerifyKind::Member
            && leave_before.is_none()
            && self.users[&id].leave.is_some();
        let now = self.tick();
        let settled = self
            .store
            .settle_member_target_check(self.scope.clone(), check.clone(), answer, now)
            .await;
        if race {
            match settled {
                Ok(None) => assert_eq!(check.reason, "ambiguous_departure"),
                Ok(Some(departure)) => panic!("stale answer applied {departure:?}"),
                Err(error) => {
                    assert!(matches!(
                        error.downcast_ref::<MemberSyncError>(),
                        Some(MemberSyncError::Stale)
                    ));
                    let refreshed = self
                        .store
                        .refresh_stale_member_target_check(self.scope.clone(), check, now)
                        .await
                        .unwrap();
                    assert_eq!(refreshed, !replaced);
                }
            }
            return true;
        }
        let departure = match settled {
            Ok(departure) => departure,
            Err(error) => {
                // A later event for this user moved the row after queueing.
                assert!(matches!(
                    error.downcast_ref::<MemberSyncError>(),
                    Some(MemberSyncError::Stale)
                ));
                assert!(
                    self.store
                        .refresh_stale_member_target_check(self.scope.clone(), check, now)
                        .await
                        .unwrap()
                );
                return true;
            }
        };
        let user = self.user(id);
        if check.kind == MemberVerifyKind::Member && user.joined.is_none() {
            let row = user.row.as_mut().unwrap();
            if let Some(at) = user.leave.take() {
                assert_eq!(check.reason, "ambiguous_departure");
                if let Some(departure) = departure {
                    assert_eq!(departure.departed_at_ms, at);
                    row.current = false;
                    row.departed = Some(at);
                } else {
                    // Ban work moved the row. A current row gets a plain
                    // member check; a banned row is already absent.
                }
            } else if row.current {
                // Verified absence without a Gateway remove has no leave time.
                row.current = false;
                row.departed = None;
            }
        }
        true
    }

    /// Start a ban attempt. A finished one did not ban: Discord refused it or
    /// the outcome is unknown. An unfinished one is still in flight.
    async fn attempt_ban(&mut self, id: i64, finish: bool) -> bool {
        let user = &self.users[&id];
        if user.banned || user.attempt.is_some() {
            return false;
        }
        let now = self.tick();
        let (store, scope) = (&self.store, self.scope.clone());
        store
            .begin_member_ban_attempt(scope.clone(), id, ATTEMPT.into(), now)
            .await
            .unwrap();
        let outcome = if !finish {
            CaseOutcome::Attempted
        } else if self.rng.random() {
            CaseOutcome::Failed
        } else {
            CaseOutcome::Uncertain
        };
        if finish {
            store
                .finish_member_ban_attempt(scope, id, ATTEMPT, outcome.clone(), now)
                .await
                .unwrap();
        }
        if !matches!(outcome, CaseOutcome::Failed) {
            self.user(id).attempt = Some(now);
        }
        true
    }

    async fn verify_attempt(&mut self, race: bool) -> bool {
        let now = self.tick();
        let Some(candidate) = self
            .store
            .next_member_pending_ban_verification(self.scope.clone(), now)
            .await
            .unwrap()
        else {
            return false;
        };
        let id = candidate.user_id;
        assert_eq!(self.users[&id].attempt, Some(candidate.started_at_ms));
        if race {
            let event = self.pick_fresh(id);
            self.fresh(id, event).await;
        }
        let banned = self.users[&id].banned;
        let settled = self
            .store
            .settle_member_pending_ban_verification(self.scope.clone(), candidate, banned, now)
            .await;
        if race {
            // A Gateway ban already cleared the attempt; anything else moved the row.
            assert!(settled.is_err());
        } else {
            settled.unwrap();
            self.user(id).attempt = None;
        }
        true
    }

    async fn cleanup(&mut self, race: bool) -> bool {
        let now = self.tick();
        let Some(candidate) = self
            .store
            .next_member_cleanup_candidate(self.scope.clone(), now)
            .await
            .unwrap()
        else {
            return false;
        };
        let id = candidate.user_id;
        assert!(
            self.users[&id].eligible_for_cleanup(),
            "cleanup offered a row the model keeps: {:?}",
            self.users[&id]
        );
        if race {
            // A rejoin, ban or new ban attempt must fence the pending delete.
            match self.rng.random_range(0..3) {
                0 => self.fresh(id, Fresh::Join).await,
                1 => self.fresh(id, Fresh::Ban).await,
                _ => assert!(self.attempt_ban(id, false).await),
            }
        }
        let settled = self
            .store
            .settle_member_cleanup(self.scope.clone(), candidate, false, now)
            .await;
        if race {
            assert!(settled.is_err());
            assert!(self.get(id).await.is_some());
        } else {
            settled.unwrap();
            let user = self.user(id);
            user.row = None;
            user.rejoin_stay = false;
            // Late payloads older than the grace period are outside this model.
            user.tokens.clear();
        }
        true
    }

    async fn get(&self, id: i64) -> Option<Row> {
        self.store
            .get_member(self.scope.clone(), id)
            .await
            .unwrap()
            .map(|profile| Row::of(&profile))
    }

    async fn check_user(&self, id: i64, context: &str) {
        assert_eq!(
            self.get(id).await,
            self.users[&id].row,
            "user {id} after {context}: {:?}",
            self.users[&id]
        );
    }

    async fn check_directory(&mut self) {
        let roster: Vec<(i64, Row)> = self
            .users
            .iter()
            .filter_map(|(id, user)| user.row.clone().map(|row| (*id, row)))
            .collect();
        let totals = self
            .store
            .directory_totals(self.scope.clone())
            .await
            .unwrap();
        assert_eq!(totals.known, roster.len() as i64);
        assert_eq!(
            totals.current,
            roster.iter().filter(|(_, row)| row.current).count() as i64
        );
        assert_eq!(
            totals.banned,
            roster.iter().filter(|(_, row)| row.banned).count() as i64
        );
        use MemberStatusFilter::*;
        let filtered = [Current, Banned, PreviouslyBanned][self.rng.random_range(0..3)];
        for status in [All, filtered] {
            let mut expected: Vec<_> = roster
                .iter()
                .filter(|(_, row)| row.matches(status))
                .collect();
            let descending: bool = self.rng.random();
            if descending {
                expected.reverse();
            }
            let mut query = MemberQuery {
                q: None,
                status,
                joined_from_ms: None,
                joined_to_ms: None,
                sort: MemberSort::UserId,
                descending,
                after: None,
                limit: self.rng.random_range(1..=3),
                include_total: true,
            };
            let mut remaining = expected.as_slice();
            loop {
                let page = self
                    .store
                    .list_members(self.scope.clone(), query.clone())
                    .await
                    .unwrap();
                assert_eq!(page.total, Some(expected.len() as i64), "{status:?}");
                let (chunk, rest) = remaining.split_at(remaining.len().min(query.limit as usize));
                let actual: Vec<_> = page
                    .members
                    .iter()
                    .map(|profile| (profile.user_id.parse::<i64>().unwrap(), Row::of(profile)))
                    .collect();
                let chunk: Vec<_> = chunk.iter().map(|(id, row)| (*id, row.clone())).collect();
                assert_eq!(actual, chunk, "{status:?} descending={descending}");
                assert_eq!(page.next_anchor.is_some(), !rest.is_empty());
                if rest.is_empty() {
                    break;
                }
                query.after = page.next_anchor;
                remaining = rest;
            }
        }
    }

    /// Work every queue to completion. The directory must then match Discord.
    async fn settle_everything(&mut self) {
        for _ in 0..64 {
            let mut busy = false;
            while self.target_check(false).await {
                busy = true;
            }
            self.now += GRACE_MS + 1;
            while self.verify_attempt(false).await {
                busy = true;
            }
            self.now += GRACE_MS + 1;
            // Half of the final deletions race a rejoin, ban or ban attempt.
            loop {
                let race = self.rng.random();
                if !self.cleanup(race).await {
                    break;
                }
                busy = true;
            }
            if !busy {
                break;
            }
        }
        for (id, user) in &self.users {
            if let Some(row) = &user.row {
                assert_eq!(row.current, user.joined.is_some(), "user {id}: {user:?}");
                assert_eq!(row.banned, user.banned, "user {id}: {user:?}");
                assert!(user.leave.is_none(), "user {id}: {user:?}");
            } else {
                assert!(user.joined.is_none() && !user.banned, "user {id}: {user:?}");
            }
            assert!(
                !user.eligible_for_cleanup(),
                "ordinary departure {id} was never cleaned up: {user:?}"
            );
        }
        self.check_directory().await;
    }
}

#[tokio::test]
async fn randomized_live_directory_matches_discord_and_fences_cleanup() {
    for seed in 0..12u64 {
        let (_f, store, scope) = ready().await;
        complete_for_checks(&store, &scope).await;
        store
            .test_db()
            .with_conn(|conn| {
                let mut tx = conn.transaction_primary_write()?;
                tx.ensure_mutation_receipt()?;
                tx.member_execute(
                    "UPDATE guild_member_seed SET case_backfill_done=1 WHERE guild_id=10",
                    (),
                )?;
                tx.commit()
            })
            .await
            .unwrap();
        let mut world = World {
            store,
            scope,
            rng: StdRng::seed_from_u64(seed),
            now: 10_000,
            users: (1..=USERS).map(|id| (id, User::default())).collect(),
        };
        for step in 0..160 {
            let id = world.rng.random_range(1..=USERS);
            let choice = world.rng.random_range(0..20);
            eprintln!("seed={seed:#x} step={step} user={id} choice={choice}");
            let acted = match choice {
                0..=7 => false,
                8..=9 => world.stale_member(id).await,
                10 => world.stale_ban(id).await,
                11..=13 => world.target_check(choice == 13).await,
                14 => world.attempt_ban(id, true).await,
                15 => {
                    let race = world.rng.random_bool(0.3);
                    world.verify_attempt(race).await
                }
                16..=17 => world.cleanup(choice == 17).await,
                18 => {
                    world.now += GRACE_MS + 1;
                    true
                }
                _ => {
                    world.check_directory().await;
                    true
                }
            };
            if !acted {
                let event = world.pick_fresh(id);
                eprintln!("  fresh {event:?}");
                world.fresh(id, event).await;
            }
            for id in 1..=USERS {
                world
                    .check_user(id, &format!("seed={seed:#x} step={step}"))
                    .await;
            }
        }
        world.settle_everything().await;
    }
}

#[tokio::test]
async fn ban_work_cannot_strand_an_ambiguous_departure_as_current() {
    for pending_ban in [false, true] {
        let (_f, store, scope) = initialized().await;
        // A second stay makes a tokenless remove ambiguous.
        store
            .observe_member(scope.clone(), observed(7, Some(1_000), 1_000))
            .await
            .unwrap();
        store
            .depart_member_checked(scope.clone(), 7, 2_000, Some(1_000))
            .await
            .unwrap();
        store
            .observe_member(scope.clone(), observed(7, Some(3_000), 3_000))
            .await
            .unwrap();
        let operation = "dddddddddddddddddddddddddddddddd".to_string();
        if pending_ban {
            store
                .begin_member_ban_attempt(scope.clone(), 7, operation.clone(), 3_100)
                .await
                .unwrap();
        } else {
            store
                .queue_member_target_check(
                    scope.clone(),
                    7,
                    MemberVerifyKind::Ban,
                    "ban_order_uncertain",
                    3_100,
                )
                .await
                .unwrap();
        }
        assert!(matches!(
            store
                .depart_member_checked(scope.clone(), 7, 4_000, None)
                .await
                .unwrap(),
            MemberDepartureDecision::NeedsVerification
        ));
        // Discord confirms there is no ban. That verification moves the row.
        if pending_ban {
            let candidate = store
                .next_member_pending_ban_verification(scope.clone(), 500_000)
                .await
                .unwrap()
                .unwrap();
            store
                .settle_member_pending_ban_verification(scope.clone(), candidate, false, 500_000)
                .await
                .unwrap();
        } else {
            let stale = store
                .next_member_target_check(scope.clone(), 5_000)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stale.kind, MemberVerifyKind::Ban);
            assert!(
                store
                    .refresh_stale_member_target_check(scope.clone(), stale, 5_000)
                    .await
                    .unwrap()
            );
            let check = store
                .next_member_target_check(scope.clone(), 5_000)
                .await
                .unwrap()
                .unwrap();
            let absent = MemberVerification {
                user_id: 7,
                revision: check.revision,
                kind: MemberVerifyKind::Ban,
                present: false,
                member: None,
                ban: None,
            };
            store
                .settle_member_target_check(scope.clone(), check, absent, 5_000)
                .await
                .unwrap();
        }
        // The captured remove is superseded, but the member is still gone.
        let check = store
            .next_member_target_check(scope.clone(), 600_000)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(check.reason, "ambiguous_departure");
        let answer = member_verification(&check, None);
        assert!(
            store
                .settle_member_target_check(scope.clone(), check, answer, 600_000)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_member(scope.clone(), 7)
                .await
                .unwrap()
                .unwrap()
                .is_current
        );
        let check = store
            .next_member_target_check(scope.clone(), 600_001)
            .await
            .unwrap()
            .expect("the departed member needs another live check");
        assert_eq!(check.reason, "superseded_departure");
        assert_eq!(check.expected_stay_id, None);
        let answer = member_verification(&check, None);
        store
            .settle_member_target_check(scope.clone(), check, answer, 600_001)
            .await
            .unwrap();
        let row = store.get_member(scope.clone(), 7).await.unwrap().unwrap();
        assert!(!row.is_current);
        // The old remove time is not rebound after its check was superseded.
        assert_eq!(row.departed_at_ms, None);
        assert!(
            store
                .next_member_target_check(scope, 10_000_000)
                .await
                .unwrap()
                .is_none()
        );
    }
}
