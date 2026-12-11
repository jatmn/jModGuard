//! Directory-side tenant lifecycle: erasure jobs and core wipe.
use super::guild_stores::{
    GuildPlacement, GuildWriteFenced, StoreId, UnfencedGuildTx, authorize_guild_write_mut,
    clear_erased_placement_conn,
};
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuildErasureJob {
    pub guild_id: i64,
    pub enrollment: GuildEnrollment,
    pub placement: GuildPlacement,
}

#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq))]
pub(crate) enum ErasureCoreStep {
    Directory,
    Placement,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ErasureCoreProgress {
    Advanced,
    Superseded,
}

pub async fn queue_guild_erasure(
    db: &Db,
    enrollment: GuildEnrollment,
    placement: GuildPlacement,
) -> Result<bool> {
    anyhow::ensure!(
        enrollment.guild_id == placement.guild_id() && enrollment.guild_id > 0,
        "invalid guild erasure"
    );
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        super::guild_stores::refuse_fenced_write(&tx, enrollment.guild_id)?;
        let existing: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM guild_erasure_jobs WHERE guild_id=?1)",
            params![enrollment.guild_id],
            |r| Ok(r.get(0)?),
        )?;
        if existing {
            tx.finish_read()?;
            return Ok(false);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO guild_erasure_jobs(guild_id,enrollment_id,joined_at_ns,store_id,placement_revision,created_at) VALUES(?1,?2,?3,?4,?5,unixepoch())",
            params![
                enrollment.guild_id,
                enrollment.id.as_str(),
                enrollment.joined_at_ns,
                placement.store_id().as_str(),
                placement.revision()
            ], 1,
        )?;
        tx.commit()?;
        Ok(true)
    })
    .await
}

pub async fn guild_erasure_queued(db: &Db, guild: i64) -> Result<bool> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let queued: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM guild_erasure_jobs WHERE guild_id=?1)",
            params![guild],
            |r| Ok(r.get(0)?),
        )?;
        tx.finish_read()?;
        Ok(queued)
    })
    .await
}

/// Returns the first queued erasure whose guild is not write-fenced.
pub async fn next_guild_erasure(db: &Db) -> Result<Option<GuildErasureJob>> {
    next_guild_erasure_after(db, None).await
}

/// One indexed lookup for an unfenced job after the cursor, wrapping once.
/// The caller advances the cursor even when the selected job cannot finish.
pub(crate) async fn next_guild_erasure_after(
    db: &Db,
    after: Option<i64>,
) -> Result<Option<GuildErasureJob>> {
    db.with_conn(move |conn| {
        const RUNNABLE_JOBS: &str = "FROM guild_erasure_jobs AS job
            WHERE NOT EXISTS(SELECT 1 FROM guild_write_fences AS fence WHERE fence.guild_id=job.guild_id)";
        // Keep fenced jobs queued and let the worker sleep when only those
        // jobs remain. A stale positive advisory still needs primary selection.
        let runnable: bool = conn.query_row_advisory(
            &format!("SELECT EXISTS(SELECT 1 {RUNNABLE_JOBS})"),
            (),
            |r| Ok(r.get(0)?),
        )?;
        if !runnable {
            return Ok(None);
        }
        let tx = conn.transaction_primary_snapshot()?;
        let select = format!(
            "SELECT job.guild_id,job.enrollment_id,job.joined_at_ns,job.store_id,job.placement_revision
             {RUNNABLE_JOBS} AND job.guild_id>?1 ORDER BY job.guild_id LIMIT 1"
        );
        let load = |after: i64| {
            tx.query_row(
                &select,
                params![after],
                |r| Ok((r.get::<i64>(0)?, r.get::<String>(1)?, r.get::<i64>(2)?, r.get::<String>(3)?, r.get::<String>(4)?)),
            ).optional()
        };
        let mut row = load(after.unwrap_or(0))?;
        if row.is_none() && after.is_some() {
            row = load(0)?;
        }
        tx.finish_read()?;
        let Some((guild_id, id, joined_at_ns, store_id, revision)) = row else {
            return Ok(None);
        };
        Ok(Some(GuildErasureJob {
            guild_id,
            enrollment: GuildEnrollment {
                guild_id,
                id,
                joined_at_ns,
            },
            placement: GuildPlacement::from_parts(guild_id, StoreId::parse(&store_id)?, revision)?,
        }))
    })
    .await
}

pub async fn finish_guild_erasure(db: &Db, job: &GuildErasureJob) -> Result<()> {
    let job = job.clone();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        {
            let mut unfenced = authorize_guild_write_mut(&mut tx, job.guild_id)?;
            finish_guild_erasure_conn(&mut unfenced, &job)?;
        }
        tx.commit()
    })
    .await
}

fn finish_guild_erasure_conn(
    unfenced: &mut UnfencedGuildTx<'_>,
    job: &GuildErasureJob,
) -> Result<()> {
    anyhow::ensure!(
        unfenced.guild_id() == job.guild_id,
        "unfenced guild capability does not match target guild"
    );
    let tx = unfenced.tx_mut();
    tx.prepare_reclaim()?;
    let removed = tx.execute_reclaim(
        "DELETE FROM guild_erasure_jobs WHERE guild_id=?1 AND enrollment_id=?2
         AND joined_at_ns=?3 AND store_id=?4 AND placement_revision=?5",
        params![
            job.guild_id,
            job.enrollment.id.as_str(),
            job.enrollment.joined_at_ns,
            job.placement.store_id().as_str(),
            job.placement.revision()
        ],
    )?;
    anyhow::ensure!(removed == 1, GuildWriteFenced);
    Ok(())
}

pub(crate) async fn advance_erasure_core_step(
    db: &Db,
    job: &GuildErasureJob,
    step: ErasureCoreStep,
) -> Result<ErasureCoreProgress> {
    let job = job.clone();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let progress = {
            let mut unfenced = authorize_guild_write_mut(&mut tx, job.guild_id)?;
            let current: bool = unfenced.tx().query_row(
                "SELECT EXISTS(SELECT 1 FROM guild_erasure_jobs WHERE guild_id=?1 AND enrollment_id=?2
                 AND joined_at_ns=?3 AND store_id=?4 AND placement_revision=?5)",
                params![
                    job.guild_id,
                    job.enrollment.id.as_str(),
                    job.enrollment.joined_at_ns,
                    job.placement.store_id().as_str(),
                    job.placement.revision()
                ],
                |row| Ok(row.get(0)?),
            )?;
            anyhow::ensure!(current, GuildWriteFenced);
            let advanced = match step {
                ErasureCoreStep::Directory => {
                    wipe_departed_directory_guild_data_conn(&mut unfenced)?
                }
                ErasureCoreStep::Placement => {
                    clear_erased_placement_conn(&mut unfenced, &job.placement)?
                }
            };
            if advanced {
                ErasureCoreProgress::Advanced
            } else {
                // A newer enrollment owns the directory, or the placement is already
                // absent. Settle only this job while that proof still holds.
                finish_guild_erasure_conn(&mut unfenced, &job)?;
                ErasureCoreProgress::Superseded
            }
        };
        tx.commit()?;
        Ok(progress)
    })
    .await
}

/// Delete a departed guild's directory-owned configuration and core moderation rows.
///
/// The write-fence check, active-enrollment check and deletes share one primary
/// transaction. A stale erasure job may still remove its closed guild-store scope,
/// but it must not wipe directory data after a newer membership has become active.
pub async fn wipe_departed_directory_guild_data(db: &Db, guild: i64) -> Result<bool> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let wiped = {
            let mut unfenced = authorize_guild_write_mut(&mut tx, guild)?;
            wipe_departed_directory_guild_data_conn(&mut unfenced)?
        };
        if wiped {
            tx.commit()?;
        } else {
            tx.finish_read()?;
        }
        Ok(wiped)
    })
    .await
}

fn wipe_departed_directory_guild_data_conn(unfenced: &mut UnfencedGuildTx<'_>) -> Result<bool> {
    let guild = unfenced.guild_id();
    let tx = unfenced.tx_mut();
    if super::enrollments::active_enrollment_conn(tx, guild)?.is_some() {
        return Ok(false);
    }
    tx.prepare_reclaim()?;
    wipe_directory_guild_data_conn(tx, guild, true)?;
    Ok(true)
}

/// Caller holds the primary write transaction and has proved departure.
pub(super) fn wipe_directory_guild_data_conn(
    tx: &crate::db_compat::Transaction,
    guild: i64,
    reclaim: bool,
) -> Result<()> {
    let mut config_changed = false;
    let mut commands_changed = false;
    let mut settings_changed = false;
    for (index, sql) in [
        "DELETE FROM rules WHERE guild_id=?1",
        "DELETE FROM commands WHERE guild_id=?1",
        "DELETE FROM templates WHERE guild_id=?1",
        "DELETE FROM log_channels WHERE guild_id=?1",
        "DELETE FROM log_filters WHERE guild_id=?1",
        "DELETE FROM badwords WHERE guild_id=?1",
        "DELETE FROM known_bad_images WHERE guild_id=?1",
        "DELETE FROM known_spam WHERE guild_id=?1",
        "DELETE FROM guild_settings WHERE guild_id=?1",
        "DELETE FROM events WHERE guild_id=?1",
        "DELETE FROM warns WHERE guild_id=?1",
        "DELETE FROM bans WHERE guild_id=?1",
        "DELETE FROM nickname_reconcile WHERE guild_id=?1",
        "DELETE FROM bot_actions WHERE guild_id=?1",
        "DELETE FROM gateway_ban_deliveries WHERE guild_id=?1",
        "DELETE FROM cleanup_delete_journal WHERE guild_id=?1",
        "DELETE FROM analytics_member_daily WHERE guild_id=?1",
        "DELETE FROM system_log_destinations WHERE guild_id=?1",
    ]
    .into_iter()
    .enumerate()
    {
        let changed = tx.execute_reclaim(sql, params![guild])? > 0;
        config_changed |= index < 9 && changed;
        commands_changed |= index == 1 && changed;
        settings_changed |= index == 8 && changed;
    }
    if config_changed {
        if reclaim {
            bump_config_version_reclaim_conn(tx)?;
        } else {
            bump_config_version_conn(tx)?;
        }
    }
    if commands_changed {
        if reclaim {
            bump_slash_version_reclaim_conn(tx)?;
        } else {
            bump_slash_registry_version_conn(tx)?;
        }
    }
    if settings_changed {
        invalidate_settings_heal_checksum_conn(tx)?;
    }
    Ok(())
}

/// Read the persisted evidence storage identity without minting a new one.
pub async fn existing_evidence_storage_id(db: &Db, configured: &str) -> Result<Option<String>> {
    if !configured.is_empty() {
        crate::db::guild_data::CaseId::try_from(configured.to_owned())?;
        return Ok(Some(configured.to_owned()));
    }
    db.with_conn(|conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let existing = tx
            .query_row(
                "SELECT value FROM meta WHERE key='evidence_storage_id'",
                (),
                |r| Ok(r.get::<String>(0)?),
            )
            .optional()?;
        tx.finish_read()?;
        Ok(existing)
    })
    .await
}

pub async fn evidence_storage_id(db: &Db, configured: &str) -> Result<String> {
    if !configured.is_empty() {
        crate::db::guild_data::CaseId::try_from(configured.to_owned())?;
        return Ok(configured.to_owned());
    }
    db.with_conn(|conn| {
        {
            let tx = conn.transaction_primary_snapshot()?;
            if let Some(existing) = tx
                .query_row(
                    "SELECT value FROM meta WHERE key='evidence_storage_id'",
                    (),
                    |r| Ok(r.get::<String>(0)?),
                )
                .optional()?
            {
                tx.finish_read()?;
                return Ok(existing);
            }
            tx.finish_read()?;
        }
        let mut tx = conn.transaction_primary_write()?;
        if let Some(existing) = tx
            .query_row(
                "SELECT value FROM meta WHERE key='evidence_storage_id'",
                (),
                |r| Ok(r.get::<String>(0)?),
            )
            .optional()?
        {
            tx.finish_read()?;
            return Ok(existing);
        }
        let id = format!("{:032x}", rand::random::<u128>());
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO meta(key,value) VALUES('evidence_storage_id',?1)",
            params![id.as_str()],
            1,
        )?;
        tx.commit()?;
        Ok(id)
    })
    .await
}

#[cfg(test)]
mod smt_conformance {
    use super::*;
    use crate::db::enrollments::{enroll_guild, retire_guild_enrollment};
    use crate::db::guild_stores::{
        StoreId, StorePolicy, assign_initial_placement, guild_placement, register_store,
    };
    use crate::db::settings::{get_settings, patch_settings};
    use std::path::PathBuf;

    struct TempCoreDb {
        db: Option<Db>,
        path: PathBuf,
    }

    impl TempCoreDb {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "jmodguard_smt_erasure_{:032x}.db",
                rand::random::<u128>()
            ));
            Self {
                db: Some(Db::open(&path, 2).unwrap()),
                path,
            }
        }

        fn db(&self) -> &Db {
            self.db.as_ref().expect("temp db open")
        }
    }

    impl Drop for TempCoreDb {
        fn drop(&mut self) {
            drop(self.db.take());
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    #[tokio::test]
    async fn smt_erasure_directory_and_placement_fences_conformance() {
        // Conformance with tests/models/erasure-and-updater-fences.smt2 (Part B):
        // Proofs #4 (rejoined-guild directory protection: active enrollment,
        // write fence, or mismatched 5-tuple prevents wipe) and #5 (stale
        // store_id or placement_revision never deletes replacement placement
        // and raises GuildWriteFenced).
        let f = TempCoreDb::new();
        let guild_id = 700_i64;
        let store_a = StoreId::new();
        let store_b = StoreId::new();
        register_store(f.db(), store_a.clone(), StorePolicy::Shared)
            .await
            .unwrap();
        register_store(f.db(), store_b.clone(), StorePolicy::Dedicated { guild_id })
            .await
            .unwrap();

        let enr_old = enroll_guild(f.db(), guild_id, 100)
            .await
            .unwrap()
            .expect("initial enrollment");
        let place_old = assign_initial_placement(f.db(), guild_id, store_a.clone())
            .await
            .unwrap();
        patch_settings(f.db(), guild_id, Some(Some("?".into())), None, None)
            .await
            .unwrap();

        // Depart old membership and queue an erasure job for it.
        retire_guild_enrollment(f.db(), guild_id, enr_old.joined_at_ns)
            .await
            .unwrap();
        queue_guild_erasure(f.db(), enr_old.clone(), place_old.clone())
            .await
            .unwrap();
        let job = next_guild_erasure(f.db())
            .await
            .unwrap()
            .expect("queued erasure job");

        // 1. Mutating any individual field of the erasure job 5-tuple
        //    (guild_id, enrollment_id, joined_at_ns, store_id, placement_revision)
        //    must fail closed with GuildWriteFenced and preserve directory data.
        let mut wrong_guild = job.clone();
        wrong_guild.guild_id += 1;
        let mut wrong_enr_id = job.clone();
        wrong_enr_id.enrollment.id = "ffffffffffffffffffffffffffffffff".into();
        let mut wrong_joined = job.clone();
        wrong_joined.enrollment.joined_at_ns += 1;
        let mut wrong_store = job.clone();
        wrong_store.placement =
            GuildPlacement::from_parts(guild_id, store_b.clone(), place_old.revision().to_owned())
                .unwrap();
        let mut wrong_rev = job.clone();
        wrong_rev.placement = GuildPlacement::from_parts(
            guild_id,
            store_a.clone(),
            format!("{:032x}", 0xbad0_cafe_u128),
        )
        .unwrap();
        for (label, bad_job) in [
            ("guild_id", wrong_guild),
            ("enrollment_id", wrong_enr_id),
            ("joined_at_ns", wrong_joined),
            ("store_id", wrong_store),
            ("placement_revision", wrong_rev),
        ] {
            let err = advance_erasure_core_step(f.db(), &bad_job, ErasureCoreStep::Directory)
                .await
                .unwrap_err();
            assert!(
                err.is::<GuildWriteFenced>(),
                "mismatched {label} must fail with GuildWriteFenced: {err:#}"
            );
            assert_eq!(get_settings(f.db(), guild_id).await.unwrap().prefix, "?");
        }

        // 2. Guild write fence must reject directory wipe with GuildWriteFenced
        //    and preserve directory data.
        let fence_gen = format!("{:032x}", 0x1111_2222_u128);
        let fence_rev = format!("{:032x}", 0x3333_4444_u128);
        f.db()
            .with_conn({
                let store_b = store_b.clone();
                move |conn| {
                    let mut tx = conn.transaction_primary_write()?;
                    tx.ensure_mutation_receipt()?;
                    tx.execute_bounded(
                        "INSERT INTO guild_write_fences(
                            guild_id, generation, phase, destination_store_id, destination_revision, created_at
                         ) VALUES(?1, ?2, 'freeze', ?3, ?4, 1)",
                        params![guild_id, fence_gen.as_str(), store_b.as_str(), fence_rev.as_str()],
                        4096,
                    )?;
                    tx.commit()
                }
            })
            .await
            .unwrap();
        let err = advance_erasure_core_step(f.db(), &job, ErasureCoreStep::Directory)
            .await
            .unwrap_err();
        assert!(
            err.is::<GuildWriteFenced>(),
            "expected GuildWriteFenced: {err:#}"
        );
        assert_eq!(get_settings(f.db(), guild_id).await.unwrap().prefix, "?");

        // Clear fence so we can test active replacement enrollment and superseded placement.
        f.db()
            .with_conn(move |conn| {
                let mut tx = conn.transaction_primary_write()?;
                tx.ensure_mutation_receipt()?;
                tx.execute_bounded(
                    "DELETE FROM guild_write_fences WHERE guild_id=?1",
                    params![guild_id],
                    4096,
                )?;
                tx.commit()
            })
            .await
            .unwrap();

        // 3. Rejoined active replacement enrollment: Directory step returns Superseded
        //    and MUST NOT wipe the rejoined guild's directory settings.
        let _enr_new = enroll_guild(f.db(), guild_id, 200).await.unwrap();
        let progress = advance_erasure_core_step(f.db(), &job, ErasureCoreStep::Directory)
            .await
            .unwrap();
        assert_eq!(progress, ErasureCoreProgress::Superseded);
        assert_eq!(get_settings(f.db(), guild_id).await.unwrap().prefix, "?");

        // 4. Stale placement fencing (SMT proof #5): test revision-only mismatch
        //    AND store_id-only mismatch individually. Each MUST raise GuildWriteFenced
        //    and leave the live replacement placement intact.
        queue_guild_erasure(f.db(), enr_old.clone(), place_old.clone())
            .await
            .unwrap();
        let stale_job = next_guild_erasure(f.db())
            .await
            .unwrap()
            .expect("re-queued stale erasure job");

        // 4a. Same store_id, superseded revision only.
        let new_rev = format!("{:032x}", 0xdead_beef_u128);
        f.db()
            .with_conn({
                let store_a = store_a.clone();
                let new_rev = new_rev.clone();
                move |conn| {
                    let mut tx = conn.transaction_primary_write()?;
                    tx.ensure_mutation_receipt()?;
                    tx.execute_bounded(
                        "UPDATE guild_store_placements
                         SET store_id=?2, revision=?3
                         WHERE guild_id=?1",
                        params![guild_id, store_a.as_str(), new_rev.as_str()],
                        4096,
                    )?;
                    tx.commit()
                }
            })
            .await
            .unwrap();
        let live_rev_only = guild_placement(f.db(), guild_id)
            .await
            .unwrap()
            .expect("live placement after revision bump");
        assert_eq!(live_rev_only.store_id(), &store_a);
        assert_eq!(live_rev_only.revision(), new_rev.as_str());
        let err = advance_erasure_core_step(f.db(), &stale_job, ErasureCoreStep::Placement)
            .await
            .unwrap_err();
        assert!(
            err.is::<GuildWriteFenced>(),
            "revision-only mismatch must raise GuildWriteFenced: {err:#}"
        );
        assert_eq!(
            guild_placement(f.db(), guild_id).await.unwrap(),
            Some(live_rev_only)
        );

        // 4b. Superseded store_id only, same revision as stale_job.
        f.db()
            .with_conn({
                let store_b = store_b.clone();
                let orig_rev = place_old.revision().to_owned();
                move |conn| {
                    let mut tx = conn.transaction_primary_write()?;
                    tx.ensure_mutation_receipt()?;
                    tx.execute_bounded(
                        "UPDATE guild_store_placements
                         SET store_id=?2, revision=?3
                         WHERE guild_id=?1",
                        params![guild_id, store_b.as_str(), orig_rev.as_str()],
                        4096,
                    )?;
                    tx.commit()
                }
            })
            .await
            .unwrap();
        let live_store_only = guild_placement(f.db(), guild_id)
            .await
            .unwrap()
            .expect("live placement after store move");
        assert_eq!(live_store_only.store_id(), &store_b);
        assert_eq!(live_store_only.revision(), place_old.revision());
        let err = advance_erasure_core_step(f.db(), &stale_job, ErasureCoreStep::Placement)
            .await
            .unwrap_err();
        assert!(
            err.is::<GuildWriteFenced>(),
            "store-only mismatch must raise GuildWriteFenced: {err:#}"
        );
        assert_eq!(
            guild_placement(f.db(), guild_id).await.unwrap(),
            Some(live_store_only)
        );
    }
}
