//! `pgarbor restore`: rebuild a verified `.pga` file from full + incremental backups and optional
//! `.pgarc` archive segments up to a PITR target (LSN or timestamp with explicit offset).
use std::path::PathBuf;
use std::sync::Arc;

use clap::Args;
use pgarbor_branches::BranchRootResolver;
use pgarbor_storage::backup::{
    format_lsn, parse_lsn, parse_timestamp_unix_ms, restore_from_backups, ARCHIVE_EXTENSION,
    RecoveryTarget, RestoreOptions,
};
use pgarbor_storage::{OsVfs, SyncMode, VerifyLevel};

use crate::cli::LevelArg;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

#[derive(Args, Debug, Clone)]
pub struct RestoreArgs {
    /// Base full `.pgbak` backup file.
    #[arg(long = "from", value_name = "FULL")]
    pub from: PathBuf,
    /// Incremental `.pgbak` backup files to apply in chain order (repeatable).
    #[arg(long = "incremental", value_name = "INC")]
    pub incremental: Vec<PathBuf>,
    /// Directory containing `.pgarc` archive segments to replay.
    #[arg(long = "archive-dir", value_name = "DIR")]
    pub archive_dir: Option<PathBuf>,
    /// Individual `.pgarc` archive segment files to replay (repeatable).
    #[arg(long = "archive", value_name = "SEG")]
    pub archive: Vec<PathBuf>,
    /// Destination `.pga` database file path.
    #[arg(short = 'o', long = "out", value_name = "FILE")]
    pub out: PathBuf,
    /// Point-in-time target LSN (e.g. `0/1A2B3C`).
    #[arg(long = "target-lsn", value_name = "LSN", conflicts_with = "target_time")]
    pub target_lsn: Option<String>,
    /// Point-in-time target timestamp with timezone offset (e.g. `2026-12-23T10:14:05+00:00`).
    #[arg(long = "target-time", value_name = "TIMESTAMP", conflicts_with = "target_lsn")]
    pub target_time: Option<String>,
    /// Replace an existing destination file.
    #[arg(long)]
    pub overwrite: bool,
    /// Verification level performed before publishing the restored file.
    #[arg(long = "verify", value_enum, default_value_t = LevelArg::Full)]
    pub verify: LevelArg,
}

pub fn run(ctx: &mut Ctx, args: &RestoreArgs) -> CliResult<Exit> {
    let target = match (&args.target_lsn, &args.target_time) {
        (Some(lsn), None) => Some(RecoveryTarget::Lsn(parse_lsn(lsn).map_err(CliError::from)?)),
        (None, Some(ts)) => {
            Some(RecoveryTarget::TimestampUnixMs(parse_timestamp_unix_ms(ts).map_err(CliError::from)?))
        }
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(CliError::usage("cannot specify both --target-lsn and --target-time"));
        }
    };

    let mut archives = args.archive.clone();
    if let Some(dir) = &args.archive_dir {
        let entries = std::fs::read_dir(dir)
            .map_err(|e| CliError::io(&format!("could not read archive directory \"{}\"", dir.display()), &e))?;
        for entry in entries {
            let path = entry
                .map_err(|e| CliError::io(&format!("could not read entry in \"{}\"", dir.display()), &e))?
                .path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == ARCHIVE_EXTENSION) {
                archives.push(path);
            }
        }
    }
    archives.sort();

    let verify = match args.verify {
        LevelArg::None => VerifyLevel::None,
        LevelArg::Roots => VerifyLevel::Roots,
        LevelArg::Full => VerifyLevel::Full,
    };
    let opts = RestoreOptions {
        sync: SyncMode::Full,
        overwrite: args.overwrite,
        verify,
        target,
    };
    let report = restore_from_backups(
        Arc::new(OsVfs::default()),
        &args.out,
        &args.from,
        &args.incremental,
        &archives,
        &BranchRootResolver,
        &opts,
    )
    .map_err(CliError::from)?;

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "restored {} (commit {}, lsn {}, {} pages, {} incrementals, {} archive segments, {} bytes)",
            report.path.display(),
            report.commit_seq,
            format_lsn(report.commit_lsn),
            report.page_count,
            report.incrementals_applied,
            report.archives_applied,
            report.file_len,
        ));
    }
    Ok(Exit::OK)
}
