//! Background archive jobs and installation maintenance.

#[forbid(unsafe_code)]
mod archive_jobs;
#[forbid(unsafe_code)]
mod artifacts;
#[forbid(unsafe_code)]
mod backup;
#[forbid(unsafe_code)]
mod backup_format;
#[forbid(unsafe_code)]
mod db_integrity;
#[forbid(unsafe_code)]
mod download;
#[forbid(unsafe_code)]
mod export;
#[forbid(unsafe_code)]
mod fsck;
#[forbid(unsafe_code)]
mod import;
#[forbid(unsafe_code)]
mod maintenance;
#[forbid(unsafe_code)]
mod range_source;
#[forbid(unsafe_code)]
mod request_deadline;
#[forbid(unsafe_code)]
mod restore;
#[forbid(unsafe_code)]
mod sqlite_process;
mod sqlite_range;
#[forbid(unsafe_code)]
mod worker;
#[forbid(unsafe_code)]
mod zip_layout;

pub use archive_jobs::ArchiveJobs;
pub use artifacts::ArchiveStorage;
pub use backup::{BackupArchive, BackupOptions, PairedPause, run_backup};
pub use download::{ArchiveDownload, ArchiveDownloadMetadata};
pub use fsck::{ArchiveInput, FsckInput, FsckReport, run_fsck};
pub use import::ImportLimits;
pub use restore::{CloudRestoreTarget, RestoreKeyring, RestoreReport, RestoreTarget, run_restore};
pub use sqlite_process::{SQLITE_VERIFIER_ARGUMENT, SqliteVerifier, run_sqlite_verifier};
#[cfg(feature = "test-support")]
pub use worker::{ArchiveOperation, JobExecution};
pub use worker::{ArchiveRunner, JobWorkerConfig};
