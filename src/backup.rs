//! Complete app-level logical backup export and restore over libSQL.
//!
//! Works identically across local SQLite and remote libSQL (Bunny Database)
//! using one streaming archive format carrying core, every configured guild
//! store, and journal-walked private evidence objects.

pub mod crypto;
pub mod engine;
pub mod format;
pub mod sql;

pub use crypto::{
    base64_decode, base64_encode, peek_archive_encryption, sha256_file_hex, sha256_hex,
};
pub use engine::{
    ExportOptions, PendingRestoreJournal, RestoreApplyError, RestoreApplyOutcome, RestoreOptions,
    RestorePhase, VerifiedArchive, apply_restore_to_deployment, confirmation_phrase_for_checksum,
    export_deployment_to_file, export_pause_owner, persistent_recovery_dir,
    preview_restore_archive, recover_interrupted_restore_before_open,
    recover_interrupted_restore_on_startup, verify_archive_file,
};
pub use format::{
    ArchiveHeader, ArchiveManifest, BackupPreview, DbTarget, ExportArtifactSummary,
    StorePolicyWire, deployment_archive_size_cap, validate_ddl_statement,
};

#[cfg(test)]
mod tests;
