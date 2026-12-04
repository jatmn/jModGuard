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
    ExportOptions, RestoreApplyOutcome, RestorePhase, VerifiedArchive, apply_restore_to_deployment,
    confirmation_phrase_for_checksum, export_deployment_to_file, preview_restore_archive,
    verify_archive_file,
};
pub use format::{
    ArchiveHeader, ArchiveManifest, BackupPreview, DbTarget, ExportArtifactSummary,
    StorePolicyWire, deployment_archive_size_cap, validate_ddl_statement,
};

#[cfg(test)]
mod tests;
