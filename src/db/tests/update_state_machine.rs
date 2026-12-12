//! Randomized update-store model: release checks, install requests, activation,
//! failure, rollback and the apply lease against an in-memory oracle.
//!
//! The model covers an application component (`api`). WebUI keeps its desired
//! release when an install fails and has its own source-reuse rules, so it is
//! outside this model.

use super::*;
use rand::{RngExt, SeedableRng, rngs::StdRng};

const COMPONENT: &str = "api";
const RELEASES: [char; 4] = ['a', 'b', 'c', 'd'];
const OWNERS: [&str; 2] = [
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
];

fn release(id: char) -> ComponentRelease {
    ComponentRelease {
        upgrade: None,
        component: COMPONENT.into(),
        channel: "latest".into(),
        release_id: format!("v1.0.{id}"),
        source_sha: id.to_string().repeat(40),
        published_at: "2026-09-23T00:00:00Z".into(),
        image: "ghcr.io/jatmn/jmodguard-api".into(),
        digest: format!("sha256:{}", id.to_string().repeat(64)),
        min_schema: 15,
        max_schema: 15,
        result_schema: 15,
        min_api: 1,
        max_api: 1,
        launcher_protocol: 1,
        launcher: Some(LauncherCompatibility {
            revision: LAUNCHER_REVISION,
            min_revision: REQUIRED_LAUNCHER_REVISION,
        }),
        base_abi: "debian-bookworm-amd64".into(),
    }
}

fn observation(now: i64) -> ComponentObservation {
    ComponentObservation {
        guild_schema: None,
        update_protocol: 0,
        launcher_revision: 0,
        baked_launcher_revision: 0,
        source_sha: "f".repeat(40),
        executable_sha256: "e".repeat(64),
        admin_sha256: None,
        base_image_sha: "b".repeat(40),
        started_at: now,
        min_schema: 15,
        max_schema: 15,
        api_capability: 1,
        self_update_enabled: true,
        base_abi: "debian-bookworm-amd64".into(),
    }
}

fn id_of(release: &Option<ComponentRelease>) -> Option<char> {
    release.as_ref().map(|r| r.digest.chars().last().unwrap())
}

/// The update row fields that decide what runs next.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    candidate: Option<char>,
    checked_at: Option<i64>,
    check_error: Option<String>,
    desired: Option<char>,
    installed: Option<char>,
    previous: Option<char>,
    installed_at: Option<i64>,
    observed_at: Option<i64>,
    state: String,
    error: Option<String>,
}

impl Row {
    fn of(update: &ComponentUpdate) -> Self {
        Self {
            candidate: id_of(&update.candidate),
            checked_at: update.checked_at,
            check_error: update.check_error.clone(),
            desired: id_of(&update.desired),
            installed: id_of(&update.installed),
            previous: id_of(&update.previous),
            installed_at: update.installed_at,
            observed_at: update.observed_at,
            state: update.state.clone(),
            error: update.last_error.clone(),
        }
    }

    /// The owner install gate: a current, successful check of this exact digest.
    fn installable(&self, id: char, now: i64) -> bool {
        self.check_error.is_none()
            && self
                .checked_at
                .is_some_and(|checked| checked <= now && now - checked < 7200)
            && self.candidate == Some(id)
            && self.installed != Some(id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lease {
    owner: Option<usize>,
    until: i64,
}

struct World {
    db: Db,
    rng: StdRng,
    /// Seed and step, for every assertion message.
    context: String,
    now: i64,
    row: Row,
    lease: Lease,
}

impl World {
    fn pick(&mut self, preferred: &[Option<char>]) -> char {
        let preferred: Vec<char> = preferred.iter().flatten().copied().collect();
        if !preferred.is_empty() && self.rng.random_bool(0.8) {
            preferred[self.rng.random_range(0..preferred.len())]
        } else {
            RELEASES[self.rng.random_range(0..RELEASES.len())]
        }
    }

    async fn check(&mut self) {
        let roll = self.rng.random_range(0..10);
        let found = self.pick(&[]);
        let (candidate, error) = match roll {
            0..=1 => (None, Some("registry unavailable".to_owned())),
            2 => (None, None),
            _ => (Some(release(found)), None),
        };
        let updated = record_update_check(
            &self.db,
            COMPONENT,
            "latest",
            candidate.clone(),
            error.clone(),
            self.now,
        )
        .await
        .unwrap();
        self.row.checked_at = Some(self.now);
        let failed = error.is_some();
        self.row.check_error = error;
        if !failed {
            self.row.candidate = id_of(&candidate);
        }
        assert_eq!(Row::of(&updated), self.row, "{}", self.context);
    }

    async fn request(&mut self) {
        let id = self.pick(&[self.row.candidate]);
        let allowed = self.row.installable(id, self.now);
        let result =
            request_component_install(&self.db, COMPONENT, &release(id).digest, self.now).await;
        assert_eq!(
            result.is_ok(),
            allowed,
            "{} request {id}: {result:?}",
            self.context
        );
        if allowed {
            self.row.desired = Some(id);
            self.row.state = "queued".into();
            self.row.error = None;
        }
    }

    /// The supervisor reports a started release ready.
    async fn activate(&mut self) {
        let id = self.pick(&[self.row.desired, self.row.installed]);
        let allowed = self.row.desired == Some(id) || self.row.installed == Some(id);
        let result = record_component_running(
            &self.db,
            COMPONENT,
            Some(release(id)),
            observation(self.now),
            self.now,
        )
        .await;
        assert_eq!(
            result.is_ok(),
            allowed,
            "{} activate {id}: {result:?}",
            self.context
        );
        if allowed {
            if self.row.installed != Some(id) {
                self.row.previous = self.row.installed;
                self.row.installed_at = Some(self.now);
            }
            self.row.installed = Some(id);
            self.row.observed_at = Some(self.now);
            self.row.state = "running".into();
            self.row.error = None;
        }
    }

    async fn heartbeat(&mut self) {
        record_component_running(&self.db, COMPONENT, None, observation(self.now), self.now)
            .await
            .unwrap();
        self.row.observed_at = Some(self.now);
    }

    /// A download, verification or spawn failure for one release.
    async fn fail(&mut self) {
        let id = self.pick(&[self.row.desired]);
        record_component_failure(&self.db, COMPONENT, &release(id), "spawn failed")
            .await
            .unwrap();
        if self.row.desired == Some(id) {
            self.row.desired = None;
            self.row.state = "failed".into();
            self.row.error = Some("spawn failed".into());
        }
    }

    /// A started release failed readiness and the supervisor restored the stored
    /// previous release. The store installs whichever release it is given.
    async fn rollback(&mut self) {
        let failed = self.pick(&[self.row.installed, self.row.desired]);
        let target = self.row.previous;
        record_component_rollback(
            &self.db,
            COMPONENT,
            &release(failed),
            target.map(release),
            observation(self.now),
            "readiness timed out",
            self.now,
        )
        .await
        .unwrap();
        self.row.installed_at = match target {
            None => None,
            Some(_) if self.row.installed == target => self.row.installed_at,
            Some(_) => Some(self.now),
        };
        self.row.installed = target;
        self.row.observed_at = Some(self.now);
        // A newer accepted request survives a stale failure and stays queued.
        let newer = self.row.desired.is_some_and(|desired| desired != failed);
        if !newer {
            self.row.desired = None;
            self.row.state = "failed".into();
            self.row.error = Some("readiness timed out".into());
        } else {
            self.row.state = "queued".into();
        }
    }

    async fn lease(&mut self) {
        // Ticks often land on the expiry instant, where the lease has just ended.
        if self.lease.until > self.now && self.rng.random_bool(0.4) {
            self.now = self.lease.until;
        }
        let owner = self.rng.random_range(0..OWNERS.len());
        let ttl = self.rng.random_range(1..=3600);
        match self.rng.random_range(0..3) {
            0 => {
                let held = claim_update_lease(&self.db, COMPONENT, OWNERS[owner], self.now, ttl)
                    .await
                    .unwrap();
                let expected = self.lease.until <= self.now;
                assert_eq!(
                    held, expected,
                    "{} claim by {owner}: {:?}",
                    self.context, self.lease
                );
                if held {
                    self.lease = Lease {
                        owner: Some(owner),
                        until: self.now + ttl,
                    };
                }
            }
            1 => {
                let held = renew_update_lease(&self.db, COMPONENT, OWNERS[owner], self.now, ttl)
                    .await
                    .unwrap();
                // An expired holder cannot renew, even before anyone else claims.
                let expected = self.lease.owner == Some(owner) && self.lease.until > self.now;
                assert_eq!(
                    held, expected,
                    "{} renew by {owner}: {:?}",
                    self.context, self.lease
                );
                if held {
                    self.lease.until = self.now + ttl;
                }
            }
            _ => {
                release_update_lease(&self.db, COMPONENT, OWNERS[owner])
                    .await
                    .unwrap();
                if self.lease.owner == Some(owner) {
                    self.lease = Lease {
                        owner: None,
                        until: 0,
                    };
                }
            }
        }
    }

    async fn check_store(&self) {
        let context = &self.context;
        let update = component_update(&self.db, COMPONENT).await.unwrap();
        assert_eq!(Row::of(&update), self.row, "{context}");
        // Ids name each release; the stored releases and observation must be
        // exactly what the transitions wrote, not just the same digest and time.
        for (stored, expected) in [
            (&update.candidate, self.row.candidate),
            (&update.desired, self.row.desired),
            (&update.installed, self.row.installed),
            (&update.previous, self.row.previous),
        ] {
            assert_eq!(stored, &expected.map(release), "{context}");
        }
        assert_eq!(
            serde_json::to_value(&update.observed).unwrap(),
            serde_json::to_value(self.row.observed_at.map(observation)).unwrap(),
            "{context}"
        );
        let (owner, until): (Option<String>, i64) = self
            .db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT lease_owner,lease_until FROM component_updates WHERE component=?1",
                    params![COMPONENT],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .unwrap();
        let owner = owner.map(|owner| OWNERS.iter().position(|o| *o == owner).unwrap());
        assert_eq!(Lease { owner, until }, self.lease, "{context}");
        // An application component's failed selection is cleared so no poll
        // retries it. (WebUI keeps it; see the module note.)
        if self.row.state == "failed" {
            assert!(
                self.row.error.is_some() && self.row.desired.is_none(),
                "{context}"
            );
        }
    }
}

#[tokio::test]
async fn randomized_update_store_matches_install_rollback_and_lease_model() {
    for seed in 0..16u64 {
        let (path, db) = open_tmp_db("update_state_machine");
        let row = Row::of(&component_update(&db, COMPONENT).await.unwrap());
        let mut world = World {
            db,
            rng: StdRng::seed_from_u64(seed),
            now: 1_000_000,
            row,
            context: String::new(),
            lease: Lease {
                owner: None,
                until: 0,
            },
        };
        for step in 0..200 {
            // Checks go stale after two hours; leases last up to one. Some ticks
            // land one second either side of the freshness edge.
            let edge = world
                .row
                .checked_at
                .map(|checked| checked + 7_199 + world.rng.random_range(0..=1));
            world.now = match edge {
                Some(edge) if edge > world.now && world.rng.random_bool(0.3) => edge,
                _ => world.now + world.rng.random_range(1..=2_400),
            };
            let choice = world.rng.random_range(0..9);
            world.context = format!("seed={seed} step={step} choice={choice}");
            match choice {
                0 => world.check().await,
                1..=2 => world.request().await,
                3 => world.activate().await,
                4 => world.heartbeat().await,
                5 => world.fail().await,
                6 => world.rollback().await,
                _ => world.lease().await,
            }
            world.check_store().await;
        }
        drop(world);
        cleanup_db(&path);
    }
}
