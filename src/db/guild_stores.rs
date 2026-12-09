//! Nonsecret directory catalog foundation. Not live routing or user authorization.
//! Initial placement is one-shot.
use super::*;
use std::collections::HashSet;

/// Opaque installation-assigned identity, never a database URL, token or provider ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreId(String);
impl StoreId {
    pub fn new() -> Self {
        Self(format!("{:032x}", rand::random::<u128>()))
    }
    pub fn parse(value: &str) -> Result<Self> {
        anyhow::ensure!(
            value.len() == 32
                && value
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "invalid guild store identity"
        );
        Ok(Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl Default for StoreId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorePolicy {
    Shared,
    Dedicated { guild_id: i64 },
}
impl StorePolicy {
    fn owner(self) -> Option<i64> {
        match self {
            Self::Shared => None,
            Self::Dedicated { guild_id } => Some(guild_id),
        }
    }
    fn permits(self, guild: i64) -> bool {
        self.owner().is_none_or(|owner| owner == guild)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRegistration {
    id: StoreId,
    policy: StorePolicy,
}
impl StoreRegistration {
    pub fn id(&self) -> &StoreId {
        &self.id
    }
    pub fn policy(&self) -> StorePolicy {
        self.policy
    }
    pub(crate) fn from_parts(id: StoreId, policy: StorePolicy) -> Self {
        Self { id, policy }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(id: StoreId, policy: StorePolicy) -> Self {
        Self::from_parts(id, policy)
    }
}

/// Initial placement identity. A revision is not a distributed writer lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuildPlacement {
    guild_id: i64,
    store_id: StoreId,
    revision: String,
}
impl GuildPlacement {
    pub fn guild_id(&self) -> i64 {
        self.guild_id
    }
    pub fn store_id(&self) -> &StoreId {
        &self.store_id
    }
    pub fn revision(&self) -> &str {
        &self.revision
    }
    pub(crate) fn from_parts(guild_id: i64, store_id: StoreId, revision: String) -> Result<Self> {
        StoreId::parse(&revision)?;
        anyhow::ensure!(guild_id > 0, "invalid guild id");
        Ok(Self {
            guild_id,
            store_id,
            revision,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CatalogConflict {
    #[error("guild store is already registered with different ownership")]
    Registration,
    #[error("guild store is not registered")]
    UnknownStore,
    #[error("dedicated store belongs to another guild")]
    DedicatedOwner,
    #[error("guild already has a different database placement")]
    Placement,
}

/// Persisted guild-scoped fence; an upgrade must not silently unlock existing state.
#[derive(Debug, thiserror::Error)]
#[error("this server has an unresolved database write fence")]
pub struct GuildWriteFenced;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuildWriteFence {
    Clear,
    Held,
}

impl GuildWriteFence {
    pub(crate) fn from_presence(present: bool) -> Self {
        if present { Self::Held } else { Self::Clear }
    }

    pub(crate) fn refuse_write(self) -> Result<()> {
        match self {
            Self::Clear => Ok(()),
            Self::Held => Err(GuildWriteFenced.into()),
        }
    }
}

fn read_guild_write_fence(conn: &impl SqlExecutor, guild: i64) -> Result<GuildWriteFence> {
    if guild <= 0 {
        return Ok(GuildWriteFence::Clear);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM guild_write_fences WHERE guild_id=?1)",
        params![guild],
        |r| Ok(GuildWriteFence::from_presence(r.get::<i64>(0)? == 1)),
    )
}

/// Proof that `guild_id` has no active row in `guild_write_fences` within the
/// borrowed executor/transaction.
///
/// Private fields guarantee this token can only be constructed by
/// [`authorize_guild_write`] or [`try_authorize_guild_write`].
pub(super) struct UnfencedGuild<'tx, E: SqlExecutor> {
    conn: &'tx E,
    guild_id: i64,
}

impl<'tx, E: SqlExecutor> UnfencedGuild<'tx, E> {
    pub(super) fn conn(&self) -> &'tx E {
        self.conn
    }

    pub(super) fn guild_id(&self) -> i64 {
        self.guild_id
    }
}

/// Proof that `guild_id` has no active row in `guild_write_fences` within the
/// borrowed mutable write transaction.
///
/// Private fields guarantee this token can only be constructed by
/// [`authorize_guild_write_mut`].
pub(super) struct UnfencedGuildTx<'tx> {
    tx: &'tx mut crate::db_compat::Transaction,
    guild_id: i64,
}

impl UnfencedGuildTx<'_> {
    pub(super) fn tx(&self) -> &crate::db_compat::Transaction {
        self.tx
    }

    pub(super) fn tx_mut(&mut self) -> &mut crate::db_compat::Transaction {
        self.tx
    }

    pub(super) fn guild_id(&self) -> i64 {
        self.guild_id
    }

    pub(super) fn as_ref(&self) -> UnfencedGuild<'_, crate::db_compat::Transaction> {
        UnfencedGuild {
            conn: self.tx,
            guild_id: self.guild_id,
        }
    }
}

pub(super) fn guild_write_fenced(conn: &impl SqlExecutor, guild: i64) -> Result<bool> {
    Ok(read_guild_write_fence(conn, guild)? == GuildWriteFence::Held)
}

pub(super) fn refuse_fenced_write(conn: &impl SqlExecutor, guild: i64) -> Result<()> {
    read_guild_write_fence(conn, guild)?.refuse_write()
}

pub(super) fn authorize_guild_write<E: SqlExecutor>(
    conn: &E,
    guild_id: i64,
) -> Result<UnfencedGuild<'_, E>> {
    refuse_fenced_write(conn, guild_id)?;
    Ok(UnfencedGuild { conn, guild_id })
}

pub(super) fn try_authorize_guild_write<E: SqlExecutor>(
    conn: &E,
    guild_id: i64,
) -> Result<Option<UnfencedGuild<'_, E>>> {
    match read_guild_write_fence(conn, guild_id)? {
        GuildWriteFence::Clear => Ok(Some(UnfencedGuild { conn, guild_id })),
        GuildWriteFence::Held => Ok(None),
    }
}

pub(super) fn authorize_guild_write_mut(
    tx: &mut crate::db_compat::Transaction,
    guild_id: i64,
) -> Result<UnfencedGuildTx<'_>> {
    refuse_fenced_write(tx, guild_id)?;
    Ok(UnfencedGuildTx { tx, guild_id })
}

pub async fn guild_is_write_fenced(db: &Db, guild: i64) -> Result<bool> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let fenced = guild_write_fenced(&tx, guild)?;
        tx.finish_read()?;
        Ok(fenced)
    })
    .await
}

/// Snapshot fences for a worker's cached guild set in one primary read. This
/// controls scheduling, not authorization of later guild-store operations.
pub async fn write_fenced_guilds(db: &Db, guilds: Vec<i64>) -> Result<HashSet<i64>> {
    anyhow::ensure!(guilds.iter().all(|guild| *guild > 0), "invalid guild id");
    if guilds.is_empty() {
        return Ok(HashSet::new());
    }
    let guilds = serde_json::to_string(&guilds)?;
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let mut stmt = tx.prepare(
            "SELECT value FROM json_each(?1) AS guild
             WHERE EXISTS(SELECT 1 FROM guild_write_fences WHERE guild_id=guild.value)",
        )?;
        let fenced = stmt
            .query_map(params![guilds], |row| Ok(row.get(0)?))?
            .collect::<std::result::Result<HashSet<i64>, _>>()?;
        drop(stmt);
        tx.finish_read()?;
        Ok(fenced)
    })
    .await
}

fn registration_conn(conn: &impl SqlExecutor, id: &StoreId) -> Result<Option<StoreRegistration>> {
    let owner = conn
        .query_row(
            "SELECT dedicated_guild_id FROM guild_store_catalog WHERE store_id=?1",
            params![id.as_str()],
            |row| Ok(row.get::<Option<i64>>(0)?),
        )
        .optional()?;
    Ok(owner.map(|owner| StoreRegistration {
        id: id.clone(),
        policy: owner.map_or(StorePolicy::Shared, |guild_id| StorePolicy::Dedicated {
            guild_id,
        }),
    }))
}

fn placement_conn(conn: &impl SqlExecutor, guild: i64) -> Result<Option<GuildPlacement>> {
    let row = conn
        .query_row(
            "SELECT p.store_id, p.revision, c.store_id IS NOT NULL, c.dedicated_guild_id
             FROM guild_store_placements p
             LEFT JOIN guild_store_catalog c ON c.store_id = p.store_id
             WHERE p.guild_id = ?1",
            params![guild],
            |row| {
                Ok((
                    row.get::<String>(0)?,
                    row.get::<String>(1)?,
                    row.get::<i64>(2)? != 0,
                    row.get::<Option<i64>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((id, revision, catalog_present, dedicated_guild_id)) = row else {
        return Ok(None);
    };
    let store_id = StoreId::parse(&id)?;
    // Fail closed if an imported/tampered catalog bypassed its storage constraints.
    anyhow::ensure!(catalog_present, CatalogConflict::UnknownStore);
    let policy = dedicated_guild_id.map_or(StorePolicy::Shared, |guild_id| {
        StorePolicy::Dedicated { guild_id }
    });
    anyhow::ensure!(policy.permits(guild), CatalogConflict::DedicatedOwner);
    StoreId::parse(&revision)?;
    Ok(Some(GuildPlacement {
        guild_id: guild,
        store_id,
        revision,
    }))
}

/// Check the guild write fence and read its validated catalog placement in a
/// single primary-routed snapshot query.
pub(crate) async fn guild_live_placement(db: &Db, guild: i64) -> Result<Option<GuildPlacement>> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let (fenced, store_id, revision, catalog_present, dedicated_guild_id): (
            bool,
            Option<String>,
            Option<String>,
            bool,
            Option<i64>,
        ) = tx.query_row(
            "SELECT
                 EXISTS(SELECT 1 FROM guild_write_fences WHERE guild_id = ?1),
                 p.store_id,
                 p.revision,
                 c.store_id IS NOT NULL,
                 c.dedicated_guild_id
             FROM (SELECT 1)
             LEFT JOIN guild_store_placements p ON p.guild_id = ?1
             LEFT JOIN guild_store_catalog c ON c.store_id = p.store_id",
            params![guild],
            |row| {
                Ok((
                    row.get::<i64>(0)? != 0,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<i64>(3)? != 0,
                    row.get(4)?,
                ))
            },
        )?;
        tx.finish_read()?;
        if fenced {
            return Err(GuildWriteFenced.into());
        }
        let (Some(id), Some(revision)) = (store_id, revision) else {
            return Ok(None);
        };
        let store_id = StoreId::parse(&id)?;
        anyhow::ensure!(catalog_present, CatalogConflict::UnknownStore);
        let policy = dedicated_guild_id.map_or(StorePolicy::Shared, |guild_id| {
            StorePolicy::Dedicated { guild_id }
        });
        anyhow::ensure!(policy.permits(guild), CatalogConflict::DedicatedOwner);
        StoreId::parse(&revision)?;
        Ok(Some(GuildPlacement {
            guild_id: guild,
            store_id,
            revision,
        }))
    })
    .await
}

pub async fn store_registration(db: &Db, id: &StoreId) -> Result<Option<StoreRegistration>> {
    let id = id.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let value = registration_conn(&tx, &id)?;
        tx.finish_read()?;
        Ok(value)
    })
    .await
}

/// Record an operator-selected identity and immutable sharing policy, not credentials.
/// Retain the same ID when retrying. A matching retry writes nothing.
pub async fn register_store(
    db: &Db,
    id: StoreId,
    policy: StorePolicy,
) -> Result<StoreRegistration> {
    anyhow::ensure!(
        policy.owner().is_none_or(|guild| guild > 0),
        "invalid dedicated guild id"
    );
    db.with_conn(move |conn| {
        {
            let tx = conn.transaction_primary_snapshot()?;
            if let Some(existing) = registration_conn(&tx, &id)? {
                anyhow::ensure!(existing.policy == policy, CatalogConflict::Registration);
                tx.finish_read()?;
                return Ok(existing);
            }
            tx.finish_read()?;
        }
        let mut tx = conn.transaction_primary_write()?;
        if let Some(existing) = registration_conn(&tx, &id)? {
            anyhow::ensure!(existing.policy == policy, CatalogConflict::Registration);
            tx.finish_read()?;
            return Ok(existing);
        }
        tx.ensure_mutation_receipt()?;
        tx.execute_rows(
            "INSERT INTO guild_store_catalog(store_id,dedicated_guild_id) VALUES(?1,?2)",
            params![id.as_str(), policy.owner()],
            1,
        )?;
        tx.commit()?;
        Ok(StoreRegistration { id, policy })
    })
    .await
}

pub async fn guild_placement(db: &Db, guild: i64) -> Result<Option<GuildPlacement>> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let value = placement_conn(&tx, guild)?;
        tx.finish_read()?;
        Ok(value)
    })
    .await
}

/// Read the active enrollment and its validated catalog placement in a single
/// primary-routed snapshot, avoiding two separate core transactions.
pub async fn enrolled_guild_placement(
    db: &Db,
    guild: i64,
) -> Result<Option<(GuildEnrollment, Option<GuildPlacement>)>> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let enrollment = super::enrollments::active_enrollment_conn(&tx, guild)?;
        let placement = if enrollment.is_some() {
            placement_conn(&tx, guild)?
        } else {
            None
        };
        tx.finish_read()?;
        Ok(enrollment.map(|enrollment| (enrollment, placement)))
    })
    .await
}

/// Assign an unplaced guild. This cannot change an existing placement or move data.
/// No membership is inferred, provisioned or authorized by the catalog entry.
pub async fn assign_initial_placement(
    db: &Db,
    guild: i64,
    store_id: StoreId,
) -> Result<GuildPlacement> {
    anyhow::ensure!(guild > 0, "invalid guild id");
    db.with_conn(move |conn| {
        assign_initial_placement_transaction(conn.transaction_primary_write()?, guild, store_id)
    })
    .await
}

enum PlacementAdmission {
    Current,
    StaleEnrollment,
    ErasurePending,
}

/// Runtime admission: retirement either precedes this check or observes the
/// placement in its own primary transaction and admits the cleanup obligation.
pub(crate) async fn admit_tenant_placement(
    db: &Db,
    enrollment: GuildEnrollment,
    store_id: StoreId,
) -> Result<Option<GuildPlacement>> {
    anyhow::ensure!(enrollment.guild_id > 0, "invalid guild id");
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_write()?;
        let current = super::enrollments::active_enrollment_conn(&tx, enrollment.guild_id)?;
        let queued: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM guild_erasure_jobs WHERE guild_id=?1)",
            params![enrollment.guild_id],
            |r| Ok(r.get(0)?),
        )?;
        let admission = if current.as_ref() != Some(&enrollment) {
            PlacementAdmission::StaleEnrollment
        } else if queued {
            PlacementAdmission::ErasurePending
        } else {
            PlacementAdmission::Current
        };
        match admission {
            PlacementAdmission::Current => {
                assign_initial_placement_transaction(tx, enrollment.guild_id, store_id).map(Some)
            }
            PlacementAdmission::StaleEnrollment | PlacementAdmission::ErasurePending => {
                tx.finish_read()?;
                Ok(None)
            }
        }
    })
    .await
}

fn assign_initial_placement_transaction(
    mut tx: crate::db_compat::Transaction,
    guild: i64,
    store_id: StoreId,
) -> Result<GuildPlacement> {
    let store = registration_conn(&tx, &store_id)?.ok_or(CatalogConflict::UnknownStore)?;
    anyhow::ensure!(store.policy.permits(guild), CatalogConflict::DedicatedOwner);
    if let Some(existing) = placement_conn(&tx, guild)? {
        anyhow::ensure!(existing.store_id == store_id, CatalogConflict::Placement);
        tx.finish_read()?;
        return Ok(existing);
    }
    let revision = format!("{:032x}", rand::random::<u128>());
    tx.ensure_mutation_receipt()?;
    tx.execute_rows(
        "INSERT INTO guild_store_placements(guild_id,store_id,revision) VALUES(?1,?2,?3)",
        params![guild, store_id.as_str(), revision.as_str()],
        1,
    )?;
    tx.commit()?;
    Ok(GuildPlacement {
        guild_id: guild,
        store_id,
        revision,
    })
}

/// Remove a placement after owned live data is erased.
pub async fn clear_erased_placement(
    db: &Db,
    guild: i64,
    expected: &GuildPlacement,
) -> Result<bool> {
    anyhow::ensure!(
        guild > 0 && expected.guild_id() == guild,
        "invalid guild id"
    );
    let expected = expected.clone();
    db.with_conn(move |conn| {
        let mut tx = conn.transaction_primary_write()?;
        let cleared = {
            let mut unfenced = authorize_guild_write_mut(&mut tx, guild)?;
            clear_erased_placement_conn(&mut unfenced, &expected)?
        };
        if cleared {
            tx.commit()?;
        } else {
            tx.finish_read()?;
        }
        Ok(cleared)
    })
    .await
}

/// Caller holds an unfenced primary write transaction for `expected.guild_id()`.
/// False proves absence.
pub(super) fn clear_erased_placement_conn(
    unfenced: &mut UnfencedGuildTx<'_>,
    expected: &GuildPlacement,
) -> Result<bool> {
    let guild = expected.guild_id();
    anyhow::ensure!(
        unfenced.guild_id() == guild,
        "unfenced guild capability does not match target guild"
    );
    let tx = unfenced.tx_mut();
    let Some(current) = placement_conn(tx, guild)? else {
        return Ok(false);
    };
    anyhow::ensure!(&current == expected, GuildWriteFenced);
    tx.prepare_reclaim()?;
    let removed = tx.execute_reclaim(
        "DELETE FROM guild_store_placements WHERE guild_id=?1 AND store_id=?2 AND revision=?3",
        params![guild, expected.store_id().as_str(), expected.revision()],
    )?;
    anyhow::ensure!(removed == 1, GuildWriteFenced);
    Ok(true)
}

pub async fn shared_store_registration(db: &Db) -> Result<Option<StoreRegistration>> {
    catalog_registration(db, None).await
}

pub async fn dedicated_store_registration(
    db: &Db,
    guild_id: i64,
) -> Result<Option<StoreRegistration>> {
    anyhow::ensure!(guild_id > 0, "invalid guild id");
    catalog_registration(db, Some(guild_id)).await
}

async fn catalog_registration(db: &Db, owner: Option<i64>) -> Result<Option<StoreRegistration>> {
    db.with_conn(move |conn| {
        let tx = conn.transaction_primary_snapshot()?;
        let row = match owner {
            None => tx
                .query_row(
                    "SELECT store_id FROM guild_store_catalog WHERE dedicated_guild_id IS NULL ORDER BY store_id LIMIT 1",
                    (),
                    |r| Ok(r.get::<String>(0)?),
                )
                .optional()?,
            Some(guild_id) => tx
                .query_row(
                    "SELECT store_id FROM guild_store_catalog WHERE dedicated_guild_id=?1 ORDER BY store_id LIMIT 1",
                    params![guild_id],
                    |r| Ok(r.get::<String>(0)?),
                )
                .optional()?,
        };
        tx.finish_read()?;
        Ok(match row {
            Some(id) => Some(StoreRegistration {
                id: StoreId::parse(&id)?,
                policy: owner.map_or(StorePolicy::Shared, |guild_id| StorePolicy::Dedicated {
                    guild_id,
                }),
            }),
            None => None,
        })
    })
    .await
}
