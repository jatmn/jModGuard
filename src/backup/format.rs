//! Typed archive structures, size caps, and AST-verified DDL validation.

use crate::capacity::DATABASE_LIMIT_BYTES;
use crate::db::guild_stores::StorePolicy;
use anyhow::{Result, bail, ensure};
use fallible_iterator::FallibleIterator;
use libsql_sqlite3_parser::ast::{Cmd, Stmt};
use libsql_sqlite3_parser::lexer::sql::Parser;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Allowance for archived private evidence objects beyond the per-database SQL budget.
pub const EVIDENCE_ARCHIVE_BUDGET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Upper bound on archive size across all databases + evidence.
pub const MAX_ARCHIVE_BYTES_CAP: u64 = 16 * 1024 * 1024 * 1024;

/// Size cap consistent with the 1 GB per-database application budget and the
/// number of configured stores, plus evidence allowance.
pub fn deployment_archive_size_cap(configured_store_count: usize) -> u64 {
    let db_count = 1u64.saturating_add(configured_store_count as u64);
    db_count
        .saturating_mul(DATABASE_LIMIT_BYTES)
        .saturating_add(EVIDENCE_ARCHIVE_BUDGET_BYTES)
        .min(MAX_ARCHIVE_BYTES_CAP)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StorePolicyWire {
    Shared,
    Dedicated {
        #[serde(
            serialize_with = "crate::ids::ser_i64_str",
            deserialize_with = "crate::ids::de_i64"
        )]
        guild_id: i64,
    },
}

impl From<StorePolicy> for StorePolicyWire {
    fn from(value: StorePolicy) -> Self {
        match value {
            StorePolicy::Shared => Self::Shared,
            StorePolicy::Dedicated { guild_id } => Self::Dedicated { guild_id },
        }
    }
}

impl StorePolicyWire {
    pub fn to_policy(&self) -> StorePolicy {
        match self {
            Self::Shared => StorePolicy::Shared,
            Self::Dedicated { guild_id } => StorePolicy::Dedicated {
                guild_id: *guild_id,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DbTarget {
    Core,
    GuildStore { store_id: String },
}

impl DbTarget {
    pub fn label(&self) -> String {
        match self {
            Self::Core => "core".to_owned(),
            Self::GuildStore { store_id } => format!("guild_store:{store_id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveStoreMeta {
    pub store_id: String,
    pub policy: StorePolicyWire,
    pub schema_family: String,
    pub schema_version: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveHeader {
    pub format_version: u8,
    pub product: String,
    pub release_version: String,
    pub created_at: String,
    pub created_at_unix: i64,
    pub core_schema_family: String,
    pub core_schema_version: i64,
    pub guild_stores: Vec<ArchiveStoreMeta>,
    pub evidence_included: bool,
    pub evidence_storage_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    pub col_type: String,
    pub pk: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaObject {
    pub object_type: String,
    pub name: String,
    pub tbl_name: String,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    pub sql: String,
    pub columns: Vec<ColumnInfo>,
    pub has_rowid: bool,
    pub pk_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbSchemaPart {
    pub target: DbTarget,
    pub schema_family: String,
    pub schema_version: i64,
    pub tables: Vec<TableSchema>,
    pub indexes: Vec<SchemaObject>,
    pub triggers: Vec<SchemaObject>,
    pub views: Vec<SchemaObject>,
}

/// Lossless SQLite typed value representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum SqlTypedValue {
    #[serde(rename = "n")]
    Null,
    #[serde(rename = "i")]
    Int(i64),
    /// IEEE-754 bit pattern of `f64` so negative zero and full precision round-trip identically.
    #[serde(rename = "r")]
    RealBits(u64),
    #[serde(rename = "s")]
    Text(String),
    /// Standard RFC 4648 base64 encoding of raw BLOB bytes.
    #[serde(rename = "b")]
    BlobBase64(String),
}

impl SqlTypedValue {
    pub fn from_libsql(value: libsql::Value) -> Self {
        match value {
            libsql::Value::Null => Self::Null,
            libsql::Value::Integer(v) => Self::Int(v),
            libsql::Value::Real(v) => Self::RealBits(v.to_bits()),
            libsql::Value::Text(v) => Self::Text(v),
            libsql::Value::Blob(v) => Self::BlobBase64(super::crypto::base64_encode(&v)),
        }
    }

    pub fn to_libsql(&self) -> Result<libsql::Value> {
        Ok(match self {
            Self::Null => libsql::Value::Null,
            Self::Int(v) => libsql::Value::Integer(*v),
            Self::RealBits(bits) => libsql::Value::Real(f64::from_bits(*bits)),
            Self::Text(v) => libsql::Value::Text(v.clone()),
            Self::BlobBase64(v) => libsql::Value::Blob(super::crypto::base64_decode(v)?),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbRowBatch {
    pub target: DbTarget,
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlTypedValue>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbSequences {
    pub target: DbTarget,
    pub sequences: Vec<(String, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbPartSummary {
    pub target: DbTarget,
    pub row_count: u64,
    pub table_counts: BTreeMap<String, u64>,
    pub part_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceObjectHeader {
    pub store_id: String,
    pub guild_id: i64,
    pub enrollment_id: String,
    pub case_id: String,
    pub evidence_id: String,
    pub storage_id: String,
    pub object_key: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceObjectEnd {
    pub object_key: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbInventoryEntry {
    pub target: DbTarget,
    pub schema_family: String,
    pub schema_version: i64,
    pub tables: usize,
    pub indexes: usize,
    pub triggers: usize,
    pub views: usize,
    pub rows: u64,
    pub part_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceInventory {
    pub included: bool,
    pub object_count: u64,
    pub total_bytes: u64,
    pub part_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveManifest {
    pub core: DbInventoryEntry,
    pub guild_stores: Vec<DbInventoryEntry>,
    pub evidence: EvidenceInventory,
    pub content_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportArtifactSummary {
    pub archive_sha256: String,
    pub content_sha256: String,
    pub archive_bytes: u64,
    pub encrypted: bool,
    pub created_at: String,
    pub created_at_unix: i64,
    pub core_schema_version: i64,
    pub guild_schema_versions: BTreeMap<String, i64>,
    pub evidence_included: bool,
    pub evidence_objects: u64,
    pub evidence_bytes: u64,
    pub core_rows: u64,
    pub guild_rows: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewDbSummary {
    pub archive_family: String,
    pub archive_version: i64,
    pub live_version: i64,
    pub will_migrate: bool,
    pub tables: usize,
    pub indexes: usize,
    pub triggers: usize,
    pub views: usize,
    pub archive_rows: u64,
    pub live_rows: u64,
    pub part_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewStoreSummary {
    pub store_id: String,
    pub policy: StorePolicyWire,
    pub archive_family: String,
    pub archive_version: i64,
    pub live_version: Option<i64>,
    pub will_migrate: bool,
    pub matched_live_store: bool,
    pub tables: usize,
    pub indexes: usize,
    pub triggers: usize,
    pub views: usize,
    pub archive_rows: u64,
    pub live_rows: Option<u64>,
    pub part_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewEvidenceSummary {
    pub included: bool,
    pub object_count: u64,
    pub total_bytes: u64,
    pub live_backend: String,
    pub part_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupPreview {
    pub archive_sha256: String,
    pub content_sha256: String,
    pub archive_bytes: u64,
    pub encrypted: bool,
    pub product: String,
    pub release_version: String,
    pub created_at: String,
    pub created_at_unix: i64,
    pub compatible: bool,
    pub refusal_reason: Option<String>,
    pub confirmation_phrase: String,
    pub core: PreviewDbSummary,
    pub guild_stores: Vec<PreviewStoreSummary>,
    pub evidence: PreviewEvidenceSummary,
    pub warnings: Vec<String>,
}

/// Validate that a DDL statement from an archive parses as a single allowed
/// CREATE statement of the exact expected kind and never touches `sqlite_*`.
pub fn validate_ddl_statement(expected_kind: &str, name: &str, sql: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && !name.to_ascii_lowercase().starts_with("sqlite_"),
        "archive DDL references reserved sqlite_* object {name:?}"
    );
    let mut parser = Parser::new(sql.as_bytes());
    let first = parser
        .next()
        .map_err(|e| anyhow::anyhow!("invalid SQL DDL for {expected_kind} {name:?}: {e}"))?;
    let Some(Cmd::Stmt(stmt)) = first else {
        bail!("empty or non-statement SQL DDL for {expected_kind} {name:?}");
    };
    let trailing = parser.next().map_err(|e| {
        anyhow::anyhow!("invalid trailing SQL DDL for {expected_kind} {name:?}: {e}")
    })?;
    ensure!(
        trailing.is_none(),
        "archive DDL for {expected_kind} {name:?} must contain exactly one SQL statement"
    );
    let valid_kind = matches!(
        (expected_kind, stmt),
        ("table", Stmt::CreateTable { .. })
            | ("index", Stmt::CreateIndex { .. })
            | ("trigger", Stmt::CreateTrigger { .. })
            | ("view", Stmt::CreateView { .. })
    );
    ensure!(
        valid_kind,
        "archive DDL for {name:?} does not match declared type {expected_kind}"
    );
    Ok(())
}

/// Validate a SQL identifier before quoting it into a query.
pub fn quote_ident(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty() && !name.contains('\0'),
        "invalid SQL identifier"
    );
    Ok(format!("\"{}\"", name.replace('"', "\"\"")))
}
