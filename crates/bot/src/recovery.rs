//! Maintenance recovery runs only after this process holds the writer lease.
//! It is restartable from the pending list, and it does not block moderation.

use crate::activation::Activation;
use crate::db::{self, Db};
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

const PENDING_KEY: &str = "maintenance_recovery_pending";

#[cfg(test)]
pub(crate) fn recovery_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(test)]
pub(crate) async fn queue(db: &Db, steps: &[&str]) -> Result<()> {
    let value = steps.join("\n");
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        db::write_meta_string_conn(&tx, PENDING_KEY, &value)?;
        tx.commit()?;
        Ok(())
    })
    .await
}

pub async fn pending(db: &Db) -> Result<Vec<String>> {
    let raw = db
        .with_conn(|conn| {
            let tx = conn.transaction_primary_snapshot()?;
            let value = db::meta_string_conn(&tx, PENDING_KEY)?;
            tx.finish_read()?;
            Ok(value)
        })
        .await?;
    Ok(split_pending(raw.as_deref()))
}

enum PendingRecovery {
    Complete,
    Queued(Vec<String>),
}

impl PendingRecovery {
    fn from_storage(raw: Option<&str>) -> Self {
        let steps = split_pending(raw);
        if steps.is_empty() {
            Self::Complete
        } else {
            Self::Queued(steps)
        }
    }

    fn acknowledge(&mut self, step: &str) -> bool {
        let Self::Queued(steps) = self else {
            return false;
        };
        if steps.first().is_none_or(|next| next != step) {
            return false;
        }
        steps.remove(0);
        if steps.is_empty() {
            *self = Self::Complete;
        }
        true
    }

    fn storage_value(&self) -> String {
        match self {
            Self::Complete => String::new(),
            Self::Queued(steps) => steps.join("\n"),
        }
    }
}

enum RecoveryRetry {
    Ready,
    Retrying(u32),
}

impl RecoveryRetry {
    fn failed(&mut self) -> Duration {
        let attempt = match self {
            Self::Ready => 1,
            Self::Retrying(attempt) => attempt.saturating_add(1),
        };
        *self = Self::Retrying(attempt);
        backoff(attempt)
    }
}

struct RecoveryFlagGuard<'a>(&'a Activation);

impl Drop for RecoveryFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.set_recovery_in_progress(false);
    }
}

/// Apply queued recovery after the lease is held. A process that does not hold
/// the lease returns without writing. Failures are logged and retried with a
/// capped delay. Losing the lease fences the open write and stops this pass.
pub async fn run(db: &Db, activation: &Arc<Activation>) -> Result<()> {
    let _clear = RecoveryFlagGuard(activation);
    if !activation.may_record() {
        return Ok(());
    }
    activation.set_recovery_in_progress(true);
    let mut retry = RecoveryRetry::Ready;
    loop {
        if !activation.may_record() {
            return Ok(());
        }
        #[cfg(test)]
        activation.wait_for_recovery_read_release().await;
        let steps = match pending(db).await {
            Ok(steps) => steps,
            Err(error) => {
                let wait = retry.failed();
                tracing::error!("maintenance recovery failed; retrying: {error:#}");
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        let Some(step) = steps.first().cloned() else {
            return Ok(());
        };
        match apply_step(db, &step).await {
            Ok(()) => retry = RecoveryRetry::Ready,
            Err(error) if lease_lost(&error) => {
                tracing::error!("maintenance recovery lost the writer lease: {error:#}");
                return Ok(());
            }
            Err(error) => {
                let wait = retry.failed();
                tracing::error!("maintenance recovery failed; retrying: {error:#}");
                tokio::time::sleep(wait).await;
            }
        }
    }
}

pub async fn apply_step(db: &Db, step: &str) -> Result<()> {
    let step = step.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction_immediate()?;
        let current = db::meta_string_conn(&tx, PENDING_KEY)?;
        let mut pending = PendingRecovery::from_storage(current.as_deref());
        if pending.acknowledge(&step) {
            let done_key = format!("maintenance_recovery_done_{step}");
            db::write_meta_string_conn(&tx, &done_key, "1")?;
            db::write_meta_string_conn(&tx, PENDING_KEY, &pending.storage_value())?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

#[cfg(test)]
pub(crate) async fn step_done(db: &Db, step: &str) -> Result<bool> {
    let key = format!("maintenance_recovery_done_{step}");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let value = db::meta_string_conn(&tx, &key)?;
        tx.finish_read()?;
        Ok(value.as_deref() == Some("1"))
    })
    .await
}

fn split_pending(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn lease_lost(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("active bot lease"))
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(200)
        .saturating_mul(1_u32.checked_shl(attempt.min(7)).unwrap_or(128))
        .min(Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn test_lock() -> &'static tokio::sync::Mutex<()> {
        super::recovery_test_lock()
    }

    fn temp_db() -> (std::path::PathBuf, Db) {
        let path = std::env::temp_dir().join(format!(
            "recovery_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (path.clone(), Db::open(&path, 2).unwrap())
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    async fn hold(db: &Db, activation: &Activation) {
        activation.mark_lock_held(true);
        assert!(
            db::claim_active_bot(
                db,
                activation.instance(),
                jmodguard::control::now_ms(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn losing_the_lease_mid_recovery_fences_the_write() {
        let _guard = test_lock().lock().await;
        let (path, db) = temp_db();
        queue(&db, &["mark-api"]).await.unwrap();
        let activation = Activation::new();
        hold(&db, &activation).await;
        // Expire the held lease inside the step's transaction, after its first
        // write. The commit fence must reject and roll back that same step.
        db.with_conn(|conn| {
            conn.execute_batch_bounded(
                "CREATE TRIGGER expire_recovery_lease AFTER INSERT ON meta
                 WHEN NEW.key = 'maintenance_recovery_done_mark-api'
                 BEGIN
                   UPDATE meta SET value = substr(value, 1, instr(value, ' ')) || '0'
                   WHERE key = 'active_bot_lease';
                 END;",
                65_536,
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let error = apply_step(&db, "mark-api").await.unwrap_err();
        assert!(lease_lost(&error), "{error:#}");
        assert!(!step_done(&db, "mark-api").await.unwrap());
        assert_eq!(pending(&db).await.unwrap(), ["mark-api"]);
        drop(db);
        cleanup(&path);
    }
}
