//! `pgarbor backup`: full and incremental page-tail backups (`.pgbak`).
//!
//! Writes every non-free page (full) or every non-free page added since `--incremental-from`
//! (incremental), along with the snapshot superblock, writer ID, page generation, and checksummed
//! trailer. Diverged or compacted sources fail with exit 1 / SQLSTATE 55000 unless
//! `--fallback-full` is supplied.
use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use pgarbor_storage::backup::{
    format_lsn, read_source_identity, record_writable_open, write_backup, BackupKind, BackupOptions,
};
use pgarbor_storage::container::options::OpenOptions;
use pgarbor_storage::{Container, OsVfs, SyncMode, VerifyLevel};

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_container_readonly, require_exists};
use crate::paths::resolve_db;

#[derive(Args, Debug, Clone)]
pub struct BackupArgs {
    /// Database file to back up.
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Output `.pgbak` backup file path.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub out: PathBuf,
    /// Previous `.pgbak` backup to extend incrementally.
    #[arg(long = "incremental-from", value_name = "BASE")]
    pub incremental_from: Option<PathBuf>,
    /// Automatically take a full backup if the source diverged or changed page generation.
    #[arg(long = "fallback-full")]
    pub fallback_full: bool,
    /// Replace an existing output file.
    #[arg(long)]
    pub overwrite: bool,
    /// Open writable to record a writer ID if none is recorded yet.
    #[arg(long = "record-writer")]
    pub record_writer: bool,
}

pub fn run(ctx: &mut Ctx, args: &BackupArgs) -> CliResult<Exit> {
    let path = resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    require_exists(&path)?;

    let container = if args.record_writer {
        let open_opts = OpenOptions {
            read_only: false,
            sync: SyncMode::Full,
            verify: VerifyLevel::Roots,
            ..OpenOptions::default()
        };
        let c = Container::open(&path, &open_opts).map_err(CliError::from)?;
        if read_source_identity(&c.snapshot()).map_err(CliError::from)?.is_none() {
            record_writable_open(&c).map_err(CliError::from)?;
        }
        c
    } else {
        open_container_readonly(&path, VerifyLevel::Roots)?
    };

    crate::open::ensure_no_pending_wal(&path, &container, "back up")?;
    let snap = container.snapshot();
    let opts = BackupOptions {
        sync: SyncMode::Full,
        overwrite: args.overwrite,
        fallback_full: args.fallback_full,
        created_unix_ms: None,
    };
    let report = write_backup(
        Arc::new(OsVfs),
        &snap,
        &args.out,
        args.incremental_from.as_deref(),
        &opts,
    )
    .map_err(CliError::from)?;

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        let kind_label = match report.kind {
            BackupKind::Full if report.fell_back_to_full => "full (fallback)",
            BackupKind::Full => "full",
            BackupKind::Incremental => "incremental",
        };
        ctx.out_line(&format!(
            "backed up {} -> {} ({kind_label}, commit {}, lsn {}, {} pages written, {} free skipped, {} bytes)",
            path.display(),
            report.path.display(),
            report.commit_seq,
            format_lsn(report.commit_lsn),
            report.pages_written,
            report.pages_skipped_free,
            report.file_len,
        ));
    }
    Ok(Exit::OK)
}
