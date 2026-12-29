//! `pgarbor archive`: write checksummed `.pgarc` page-tail archive segments.
//!
//! Refuses known PostgreSQL physical archive tools (`pgbackrest`, `wal-g`, `wal-e`, `barman`,
//! `pg_basebackup`, `pg_receivewal`, `pg_rewind`, ...) in `--archive-command` with exit 8
//! (SQLSTATE `0A000`).
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Args;
use pgarbor_storage::backup::{
    check_archive_command, format_lsn, read_archive_manifest, read_source_identity,
    record_writable_open, write_archive_segment, ArchiveSegmentMeta, BackupOptions,
    ARCHIVE_EXTENSION,
};
use pgarbor_storage::container::options::OpenOptions;
use pgarbor_storage::{Container, OsVfs, SyncMode, VerifyLevel};

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_container_readonly, require_exists};
use crate::paths::resolve_db;

#[derive(Args, Debug, Clone)]
pub struct ArchiveArgs {
    /// Database file to archive.
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Directory receiving `.pgarc` archive segments.
    #[arg(short = 'd', long = "dir", value_name = "DIR")]
    pub dir: PathBuf,
    /// Previous `.pgarc` segment to extend (defaults to the latest matching segment in `--dir`).
    #[arg(long = "prev", value_name = "SEG")]
    pub prev: Option<PathBuf>,
    /// Optional command invoked after writing the segment (`%p` = path, `%f` = filename).
    /// Known PostgreSQL physical archive tools are refused with SQLSTATE 0A000.
    #[arg(long = "archive-command", value_name = "CMD")]
    pub archive_command: Option<String>,
    /// Open writable to record a writer ID if none is recorded yet.
    #[arg(long = "record-writer")]
    pub record_writer: bool,
}

pub fn run(ctx: &mut Ctx, args: &ArchiveArgs) -> CliResult<Exit> {
    if let Some(cmd) = &args.archive_command {
        check_archive_command(cmd).map_err(CliError::from)?;
    }
    let path = resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    require_exists(&path)?;

    std::fs::create_dir_all(&args.dir)
        .map_err(|e| CliError::io(&format!("could not create archive directory \"{}\"", args.dir.display()), &e))?;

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

    crate::open::ensure_no_pending_wal(&path, &container, "archive")?;
    let snap = container.snapshot();
    let vfs = Arc::new(OsVfs);
    let (prev_path, next_seg_no) = match &args.prev {
        Some(p) => {
            let (_hdr, meta, _sb) = read_archive_manifest(vfs.as_ref(), p).map_err(CliError::from)?;
            (Some(p.clone()), meta.segment_no.saturating_add(1))
        }
        None => match find_latest_segment(vfs.as_ref(), &args.dir, snap.db_uuid())? {
            Some((p, meta)) => (Some(p), meta.segment_no.saturating_add(1)),
            None => (None, 1),
        },
    };

    let seg_name = format!("{next_seg_no:016x}-{:016x}.{ARCHIVE_EXTENSION}", snap.commit_seq().0);
    let seg_path = args.dir.join(&seg_name);
    let opts = BackupOptions {
        sync: SyncMode::Full,
        overwrite: false,
        fallback_full: false,
        created_unix_ms: None,
    };
    let report = write_archive_segment(
        vfs,
        &snap,
        &seg_path,
        prev_path.as_deref(),
        next_seg_no,
        &opts,
    )
    .map_err(CliError::from)?;

    if let Some(cmd) = args.archive_command.as_deref().filter(|s| !s.trim().is_empty()) {
        run_archive_command(cmd, &seg_path, &seg_name)?;
    }

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "archived {} -> {} (segment {}, commits {}..={}, lsn {}, {} pages written, {} bytes)",
            path.display(),
            report.path.display(),
            report.segment_no,
            report.from_commit_seq,
            report.to_commit_seq,
            format_lsn(report.commit_lsn),
            report.pages_written,
            report.file_len,
        ));
    }
    Ok(Exit::OK)
}

fn find_latest_segment(
    vfs: &OsVfs,
    dir: &Path,
    db_uuid: pgarbor_common::DatabaseUuid,
) -> CliResult<Option<(PathBuf, ArchiveSegmentMeta)>> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| CliError::io(&format!("could not read archive directory \"{}\"", dir.display()), &e))?;
    let mut best: Option<(PathBuf, ArchiveSegmentMeta)> = None;
    for entry in entries {
        let p = entry
            .map_err(|e| CliError::io(&format!("could not read entry in \"{}\"", dir.display()), &e))?
            .path();
        if !p.is_file() || !p.extension().is_some_and(|e| e == ARCHIVE_EXTENSION) {
            continue;
        }
        let (_hdr, meta, _sb) = read_archive_manifest(vfs, &p).map_err(CliError::from)?;
        if meta.db_uuid != db_uuid {
            continue;
        }
        let replace = match &best {
            None => true,
            Some((_, cur)) => {
                meta.to_commit_seq > cur.to_commit_seq
                    || (meta.to_commit_seq == cur.to_commit_seq && meta.segment_no > cur.segment_no)
            }
        };
        if replace {
            best = Some((p, meta));
        }
    }
    Ok(best)
}

fn run_archive_command(template: &str, seg_path: &Path, seg_name: &str) -> CliResult<()> {
    let path_str = seg_path.to_string_lossy();
    let expanded = template.replace("%p", &path_str).replace("%f", seg_name);
    #[cfg(unix)]
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&expanded)
        .status()
        .map_err(|e| CliError::io("could not execute archive_command", &e))?;
    #[cfg(windows)]
    let status = std::process::Command::new("cmd")
        .arg("/C")
        .arg(&expanded)
        .status()
        .map_err(|e| CliError::io("could not execute archive_command", &e))?;
    if !status.success() {
        return Err(CliError::new(
            Exit::FAILURE,
            format!("archive_command failed with status {status}"),
        )
        .with_hint("Archiving did not succeed; retain segments and inspect destination disk space."));
    }
    Ok(())
}
