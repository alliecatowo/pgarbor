//! `pgarbor replicate`: Litestream-style immutable CoW page streaming to a local or S3 object store
//! (`#190`), backed by `pgarbor_repl::object_store` and `pgarbor_repl::s3_store`.
//!
//! Subcommands and modes:
//! - `pgarbor replicate [FILE] --target <DIR|s3://bucket/prefix> [--endpoint URL] [--region R] [--once | --interval <MS>] [--json]`
//! - `pgarbor replicate verify --target <DIR|s3://bucket/prefix> [--endpoint URL] [--region R] [--json]`
//! - `pgarbor replicate restore --target <DIR|s3://bucket/prefix> --to <PATH> [--commit-seq <N>] [--endpoint URL] [--region R] [--json]`
//! - `pgarbor replicate status --target <DIR|s3://bucket/prefix> [--endpoint URL] [--region R] [--json]`
//!
//! Encrypted containers fail closed with SQLSTATE `0A000` (`REPL-OBJSTORE-ENC`, exit 8).
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand};
use pgarbor_common::{DatabaseUuid, PgError, Result as PgResult, SqlState};
use pgarbor_repl::object_store::{
    read_manifest, restore_to, sync_snapshot, verify_store, LocalObjectStore, ObjStoreManifest,
    ObjStoreSyncReport, ObjectStore, SegmentKind,
};
use pgarbor_repl::s3_store::{is_s3_uri, S3Config, S3ObjectStore};
use pgarbor_storage::container::recovery::read_slots;
use pgarbor_storage::format::consts::FEATURE_ENCRYPTED_PAGES;
use pgarbor_storage::io::{OpenMode, Vfs};
use pgarbor_storage::{OsVfs, VerifyLevel};
use serde::Serialize;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_container_readonly, require_exists};
use crate::paths::resolve_db;

#[derive(Args, Debug, Clone, Default)]
pub struct S3TargetFlags {
    /// Custom S3 endpoint URL (e.g. http://127.0.0.1:9000 for MinIO/LocalStack/R2).
    #[arg(long, value_name = "URL")]
    pub endpoint: Option<String>,
    /// AWS region override for SigV4 signing (defaults to $AWS_REGION or us-east-1).
    #[arg(long, value_name = "REGION")]
    pub region: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct ReplicateArgs {
    #[command(subcommand)]
    pub action: Option<ReplicateCommand>,
    /// Database file to stream (may be given with --db or $PGARBOR_DB instead).
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Local directory or `s3://bucket[/prefix]` object store target.
    #[arg(long, value_name = "TARGET")]
    pub target: Option<String>,
    #[command(flatten)]
    pub s3: S3TargetFlags,
    /// Stream the current committed snapshot once and exit.
    #[arg(long, conflicts_with = "interval")]
    pub once: bool,
    /// Continuously poll and stream committed snapshots every MS milliseconds until signalled.
    #[arg(long, value_name = "MS", conflicts_with = "once")]
    pub interval: Option<u64>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReplicateCommand {
    /// Verify every segment and page object SHA-256 digest in an object store.
    #[command(after_help = "Examples:\n  pgarbor replicate verify --target store\n  pgarbor replicate verify --target store --json")]
    Verify(ReplicateStoreArgs),
    /// Restore a verified `.pga` file from an object store (optionally at a commit sequence).
    #[command(after_help = "Examples:\n  pgarbor replicate restore --target store --to restored.pga\n  pgarbor replicate restore --target store --to pitr.pga --commit-seq 4 --json")]
    Restore(ReplicateRestoreArgs),
    /// Show manifest metadata and segment summary for an object store.
    #[command(after_help = "Examples:\n  pgarbor replicate status --target store\n  pgarbor replicate status --target store --json")]
    Status(ReplicateStoreArgs),
}

#[derive(Args, Debug, Clone)]
pub struct ReplicateStoreArgs {
    /// Local directory or `s3://bucket[/prefix]` object store target.
    #[arg(long, value_name = "TARGET")]
    pub target: String,
    #[command(flatten)]
    pub s3: S3TargetFlags,
}

#[derive(Args, Debug, Clone)]
pub struct ReplicateRestoreArgs {
    /// Local directory or `s3://bucket[/prefix]` object store target.
    #[arg(long, value_name = "TARGET")]
    pub target: String,
    /// Destination `.pga` database file path.
    #[arg(long, value_name = "PATH")]
    pub to: PathBuf,
    /// Optional commit sequence for point-in-time restore (defaults to latest).
    #[arg(long = "commit-seq", value_name = "N")]
    pub commit_seq: Option<u64>,
    #[command(flatten)]
    pub s3: S3TargetFlags,
}

#[derive(Debug, Clone, Serialize)]
struct SyncJsonReport {
    path: String,
    target: String,
    committed: bool,
    kind: Option<&'static str>,
    commit_seq: u64,
    page_count: u64,
    page_generation: u64,
    pages_uploaded: u64,
    pages_deduplicated: u64,
    pages_skipped: u64,
    bytes_uploaded: u64,
    segment_key: Option<String>,
    segment_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyJsonReport {
    target: String,
    ok: bool,
    segments_verified: usize,
    objects_verified: u64,
    latest_commit_seq: u64,
}

#[derive(Debug, Clone, Serialize)]
struct RestoreJsonReport {
    target: String,
    path: String,
    db_uuid: String,
    commit_seq: u64,
    page_count: u64,
    page_size: u32,
    page_generation: u64,
    segments_applied: usize,
    pages_restored: u64,
    bytes_written: u64,
}

#[derive(Debug, Clone, Serialize)]
struct SegmentStatus {
    commit_seq: u64,
    base_commit_seq: u64,
    kind: &'static str,
    from_page_count: u64,
    to_page_count: u64,
    page_count_stored: u64,
    key: String,
    sha256: String,
}

#[derive(Debug, Clone, Serialize)]
struct StatusJsonReport {
    target: String,
    initialized: bool,
    version: Option<u32>,
    db_uuid: Option<String>,
    page_size: Option<u32>,
    page_generation: Option<u64>,
    latest_commit_seq: Option<u64>,
    segment_count: usize,
    base_segments: usize,
    incremental_segments: usize,
    latest_segment: Option<SegmentStatus>,
}

pub fn run(ctx: &mut Ctx, args: &ReplicateArgs) -> CliResult<Exit> {
    match &args.action {
        Some(ReplicateCommand::Verify(a)) => run_verify(ctx, a),
        Some(ReplicateCommand::Restore(a)) => run_restore(ctx, a),
        Some(ReplicateCommand::Status(a)) => run_status(ctx, a),
        None => run_sync(ctx, args),
    }
}

fn kind_label(kind: SegmentKind) -> &'static str {
    match kind {
        SegmentKind::Base => "base",
        SegmentKind::Incremental => "incremental",
    }
}

fn check_not_encrypted(path: &Path) -> CliResult<()> {
    let vfs = OsVfs;
    if let Ok(file) = vfs.open(path, OpenMode::ReadOnly)
        && let Ok(slots) = read_slots(file.as_ref(), path)
        && slots.iter().any(|s| s.valid().is_some_and(|sb| (sb.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0))
    {
        return Err(CliError::from(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "streaming encrypted containers to an object store is not yet supported",
            )
            .with_detail("pgarbor-unimplemented: REPL-OBJSTORE-ENC"),
        ));
    }
    Ok(())
}

#[derive(Debug)]
enum StoreBackend {
    Local(LocalObjectStore),
    S3(Box<S3ObjectStore>),
}

impl ObjectStore for StoreBackend {
    fn put(&self, key: &str, data: &[u8]) -> PgResult<()> {
        match self { Self::Local(s) => s.put(key, data), Self::S3(s) => s.put(key, data) }
    }
    fn get(&self, key: &str) -> PgResult<Option<Vec<u8>>> {
        match self { Self::Local(s) => s.get(key), Self::S3(s) => s.get(key) }
    }
    fn exists(&self, key: &str) -> PgResult<bool> {
        match self { Self::Local(s) => s.exists(key), Self::S3(s) => s.exists(key) }
    }
    fn put_atomic(&self, key: &str, data: &[u8]) -> PgResult<()> {
        match self { Self::Local(s) => s.put_atomic(key, data), Self::S3(s) => s.put_atomic(key, data) }
    }
}

fn open_store(target: &str, s3: &S3TargetFlags) -> CliResult<StoreBackend> {
    if is_s3_uri(target) {
        let mut cfg = S3Config::from_uri_and_env(target, s3.endpoint.as_deref(), s3.region.as_deref())
            .map_err(CliError::from)?;
        cfg.sslrootcert = std::env::var_os("PGARBOR_S3_CA_CERT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let store = S3ObjectStore::new(cfg).map_err(CliError::from)?;
        return Ok(StoreBackend::S3(Box::new(store)));
    }
    if s3.endpoint.is_some() || s3.region.is_some() {
        return Err(CliError::usage("--endpoint and --region require an s3:// target"));
    }
    Ok(StoreBackend::Local(LocalObjectStore::new(target)))
}

fn sync_once(path: &Path, store: &StoreBackend) -> CliResult<ObjStoreSyncReport> {
    check_not_encrypted(path)?;
    let container = open_container_readonly(path, VerifyLevel::Roots)?;
    let snap = container.snapshot();
    sync_snapshot(store, &snap, container.vfs().is_encrypted()).map_err(CliError::from)
}

fn to_sync_json(path: &Path, target: &str, report: &ObjStoreSyncReport) -> SyncJsonReport {
    SyncJsonReport {
        path: path.display().to_string(),
        target: target.to_string(),
        committed: report.committed,
        kind: report.kind.map(kind_label),
        commit_seq: report.commit_seq,
        page_count: report.page_count,
        page_generation: report.page_generation,
        pages_uploaded: report.pages_uploaded,
        pages_deduplicated: report.pages_deduplicated,
        pages_skipped: report.pages_skipped,
        bytes_uploaded: report.bytes_uploaded,
        segment_key: report.segment_key.clone(),
        segment_sha256: report.segment_sha256.clone(),
    }
}

fn format_sync_line(report: &SyncJsonReport) -> String {
    if report.committed {
        let kind = report.kind.unwrap_or("unknown");
        format!(
            "replicated {} -> {} ({kind}, commit {}, {} pages uploaded, {} deduped, {} skipped, {} bytes)",
            report.path,
            report.target,
            report.commit_seq,
            report.pages_uploaded,
            report.pages_deduplicated,
            report.pages_skipped,
            report.bytes_uploaded,
        )
    } else {
        format!(
            "up to date {} -> {} (commit {}, {} pages)",
            report.path, report.target, report.commit_seq, report.page_count,
        )
    }
}

fn run_sync(ctx: &mut Ctx, args: &ReplicateArgs) -> CliResult<Exit> {
    let target = args
        .target
        .as_deref()
        .ok_or_else(|| CliError::usage("--target <DIR|s3://bucket/prefix> is required"))?;
    if args.interval == Some(0) {
        return Err(CliError::usage("--interval must be greater than 0"));
    }
    let path = resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    require_exists(&path)?;
    let store = open_store(target, &args.s3)?;

    let Some(interval_ms) = args.interval else {
        let report = sync_once(&path, &store)?;
        let out = to_sync_json(&path, target, &report);
        if ctx.json {
            ctx.emit_json(&out)?;
        } else {
            ctx.out_line(&format_sync_line(&out));
        }
        return Ok(Exit::OK);
    };

    let _guard = crate::signals::guard()
        .map_err(|e| CliError::io("could not install signal handlers", &e))?;
    let interval = Duration::from_millis(interval_ms);
    let mut first = true;
    loop {
        if crate::signals::shutdown_requested() {
            return Ok(Exit::OK);
        }
        let report = sync_once(&path, &store)?;
        if first || report.committed {
            let out = to_sync_json(&path, target, &report);
            if ctx.json {
                ctx.emit_json_line(&out)?;
            } else {
                ctx.out_line(&format_sync_line(&out));
            }
        }
        first = false;
        if crate::signals::shutdown_requested() || !crate::signals::pause(interval) {
            return Ok(Exit::OK);
        }
    }
}

fn run_verify(ctx: &mut Ctx, args: &ReplicateStoreArgs) -> CliResult<Exit> {
    let store = open_store(&args.target, &args.s3)?;
    let report = verify_store(&store).map_err(CliError::from)?;
    let out = VerifyJsonReport {
        target: args.target.clone(),
        ok: true,
        segments_verified: report.segments_verified,
        objects_verified: report.objects_verified,
        latest_commit_seq: report.latest_commit_seq,
    };
    if ctx.json {
        ctx.emit_json(&out)?;
    } else {
        ctx.out_line(&format!(
            "verified {}: {} segment(s), {} object(s), latest commit {}",
            out.target, out.segments_verified, out.objects_verified, out.latest_commit_seq,
        ));
    }
    Ok(Exit::OK)
}

fn run_restore(ctx: &mut Ctx, args: &ReplicateRestoreArgs) -> CliResult<Exit> {
    let store = open_store(&args.target, &args.s3)?;
    let report = restore_to(&store, &args.to, args.commit_seq).map_err(CliError::from)?;
    let out = RestoreJsonReport {
        target: args.target.clone(),
        path: report.path.display().to_string(),
        db_uuid: DatabaseUuid(report.db_uuid).to_hyphenated(),
        commit_seq: report.commit_seq,
        page_count: report.page_count,
        page_size: report.page_size,
        page_generation: report.page_generation,
        segments_applied: report.segments_applied,
        pages_restored: report.pages_restored,
        bytes_written: report.bytes_written,
    };
    if ctx.json {
        ctx.emit_json(&out)?;
    } else {
        ctx.out_line(&format!(
            "restored {} -> {} (commit {}, {} segment(s), {} page(s), {} bytes)",
            out.target, out.path, out.commit_seq, out.segments_applied, out.pages_restored, out.bytes_written,
        ));
    }
    Ok(Exit::OK)
}

fn status_from_manifest(target: &str, manifest: Option<ObjStoreManifest>) -> StatusJsonReport {
    let Some(m) = manifest else {
        return StatusJsonReport {
            target: target.to_string(),
            initialized: false,
            version: None,
            db_uuid: None,
            page_size: None,
            page_generation: None,
            latest_commit_seq: None,
            segment_count: 0,
            base_segments: 0,
            incremental_segments: 0,
            latest_segment: None,
        };
    };
    let base_segments = m.segments.iter().filter(|s| s.kind == SegmentKind::Base).count();
    let incremental_segments = m.segments.len().saturating_sub(base_segments);
    let latest_segment = m.segments.last().map(|s| SegmentStatus {
        commit_seq: s.commit_seq,
        base_commit_seq: s.base_commit_seq,
        kind: kind_label(s.kind),
        from_page_count: s.from_page_count,
        to_page_count: s.to_page_count,
        page_count_stored: s.page_count_stored,
        key: s.key.clone(),
        sha256: s.sha256.clone(),
    });
    StatusJsonReport {
        target: target.to_string(),
        initialized: true,
        version: Some(m.version),
        db_uuid: Some(DatabaseUuid(m.db_uuid).to_hyphenated()),
        page_size: Some(m.page_size),
        page_generation: Some(m.page_generation),
        latest_commit_seq: Some(m.latest_commit_seq),
        segment_count: m.segments.len(),
        base_segments,
        incremental_segments,
        latest_segment,
    }
}

fn run_status(ctx: &mut Ctx, args: &ReplicateStoreArgs) -> CliResult<Exit> {
    let store = open_store(&args.target, &args.s3)?;
    let manifest = read_manifest(&store).map_err(CliError::from)?;
    let out = status_from_manifest(&args.target, manifest);
    if ctx.json {
        ctx.emit_json(&out)?;
    } else if !out.initialized {
        ctx.out_line(&format!("status: not initialized ({})", out.target));
    } else {
        ctx.out_line(&format!("target: {}", out.target));
        if let Some(uuid) = &out.db_uuid {
            ctx.out_line(&format!("db_uuid: {uuid}"));
        }
        if let Some(ps) = out.page_size {
            ctx.out_line(&format!("page_size: {ps}"));
        }
        if let Some(page_gen) = out.page_generation {
            ctx.out_line(&format!("page_generation: {page_gen}"));
        }
        if let Some(seq) = out.latest_commit_seq {
            ctx.out_line(&format!("latest_commit_seq: {seq}"));
        }
        ctx.out_line(&format!(
            "segments: {} ({} base, {} incremental)",
            out.segment_count, out.base_segments, out.incremental_segments
        ));
        if let Some(seg) = &out.latest_segment {
            ctx.out_line(&format!(
                "latest_segment: {} ({}, commit {}, pages {}..={}, {} stored)",
                seg.key, seg.kind, seg.commit_seq, seg.from_page_count, seg.to_page_count, seg.page_count_stored
            ));
        }
    }
    Ok(Exit::OK)
}

#[cfg(test)]
#[path = "replicate_tests.rs"]
mod tests;
