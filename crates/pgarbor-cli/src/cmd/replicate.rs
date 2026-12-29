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
use pgarbor_repl::s3_store::{is_s3_uri, S3ObjectStore};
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
    let vfs = OsVfs::default();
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
        let store = S3ObjectStore::from_uri_and_env(target, s3.endpoint.as_deref(), s3.region.as_deref())
            .map_err(CliError::from)?;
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
mod tests {
    use super::*;
    use pgarbor::{Database, OpenOptions, SessionOptions, StatementResult};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct TestBuf(Arc<Mutex<Vec<u8>>>);

    impl TestBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
        }
    }

    impl Write for TestBuf {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run_cli(args: &[&str]) -> (Exit, String, String) {
        let out = TestBuf::default();
        let err = TestBuf::default();
        let out_c = out.clone();
        let err_c = err.clone();
        let exit = crate::run_with(args.iter().copied(), |cli| {
            Ctx::with_sinks(cli.json, Box::new(out_c), Box::new(err_c))
        });
        (exit, out.text(), err.text())
    }

    fn dump_rows(db: &Database, sql: &str) -> Vec<Vec<String>> {
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query(sql)
            .expect("query")
            .into_iter()
            .filter_map(|o| match o.result {
                StatementResult::Rows { rows, .. } => Some(rows),
                _ => None,
            })
            .flatten()
            .map(|r| r.into_iter().map(|d| format!("{d:?}")).collect())
            .collect()
    }

    #[test]
    fn replicate_once_status_verify_and_pitr_restore_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("live.pga");
        let store_dir = dir.path().join("store");
        let pitr_path = dir.path().join("pitr.pga");
        let full_path = dir.path().join("full.pga");

        let db_s = db_path.to_str().expect("utf8");
        let store_s = store_dir.to_str().expect("utf8");
        let pitr_s = pitr_path.to_str().expect("utf8");
        let full_s = full_path.to_str().expect("utf8");

        // Status on an empty store succeeds with initialized=false.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "status", "--target", store_s]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["initialized"], false);
        assert_eq!(v["segment_count"], 0);

        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        {
            let mut s = db.session("main", SessionOptions::default()).expect("session");
            s.simple_query("CREATE TABLE items (id int primary key, body text)").expect("ddl");
            s.simple_query("INSERT INTO items VALUES (1, 'one'), (2, 'two')").expect("ins1");
        }
        let seq1 = db.engine().container().commit_seq().0;
        let rows1 = dump_rows(&db, "SELECT id, body FROM items ORDER BY id");
        db.close().expect("close");
        drop(db);

        // Base snapshot sync.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["committed"], true);
        assert_eq!(v["kind"], "base");
        assert_eq!(v["commit_seq"], seq1);

        // Second sync at same commit_seq is a no-op.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["committed"], false);

        // Append more writes and sync incremental segment.
        let db = Database::open(&db_path, OpenOptions::default()).expect("reopen");
        {
            let mut s = db.session("main", SessionOptions::default()).expect("session");
            s.simple_query("INSERT INTO items VALUES (3, 'three')").expect("ins2");
            s.simple_query("UPDATE items SET body = 'one-v2' WHERE id = 1").expect("upd");
        }
        let seq2 = db.engine().container().commit_seq().0;
        let rows2 = dump_rows(&db, "SELECT id, body FROM items ORDER BY id");
        db.close().expect("close");
        drop(db);
        assert!(seq2 > seq1);

        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["committed"], true);
        assert_eq!(v["kind"], "incremental");
        assert_eq!(v["commit_seq"], seq2);

        // Status reports 2 segments (1 base, 1 incremental).
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "status", "--target", store_s]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["initialized"], true);
        assert_eq!(v["segment_count"], 2);
        assert_eq!(v["base_segments"], 1);
        assert_eq!(v["incremental_segments"], 1);
        assert_eq!(v["latest_commit_seq"], seq2);

        // Human status works too.
        let (e, out, err) = run_cli(&["pgarbor", "replicate", "status", "--target", store_s]);
        assert_eq!(e, Exit::OK, "err={err}");
        assert!(out.contains("segments: 2 (1 base, 1 incremental)"), "out={out}");

        // Verify passes.
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "verify", "--target", store_s]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["ok"], true);
        assert_eq!(v["segments_verified"], 2);

        // PITR restore to seq1.
        let seq1_s = seq1.to_string();
        let (e, out, err) = run_cli(&[
            "pgarbor", "--json", "replicate", "restore", "--target", store_s, "--to", pitr_s, "--commit-seq", &seq1_s,
        ]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["commit_seq"], seq1);
        assert_eq!(v["segments_applied"], 1);
        let pitr_db = Database::open(&pitr_path, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open pitr");
        assert_eq!(dump_rows(&pitr_db, "SELECT id, body FROM items ORDER BY id"), rows1);
        pitr_db.close().expect("close pitr");

        // Full restore to latest (seq2).
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "restore", "--target", store_s, "--to", full_s]);
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["commit_seq"], seq2);
        assert_eq!(v["segments_applied"], 2);
        let full_db = Database::open(&full_path, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open full");
        assert_eq!(dump_rows(&full_db, "SELECT id, body FROM items ORDER BY id"), rows2);
        full_db.close().expect("close full");
    }

    #[test]
    fn replicate_rejects_missing_target_and_zero_interval() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("app.pga");
        let store_dir = dir.path().join("store");
        let db_s = db_path.to_str().expect("utf8");
        let store_s = store_dir.to_str().expect("utf8");

        let (e, _, err) = run_cli(&["pgarbor", "replicate", db_s, "--once"]);
        assert_eq!(e, Exit::USAGE, "err={err}");

        let (e, _, err) = run_cli(&["pgarbor", "replicate", db_s, "--target", store_s, "--interval", "0"]);
        assert_eq!(e, Exit::USAGE, "err={err}");
    }

    #[test]
    fn replicate_interval_exits_cleanly_on_shutdown_signal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("loop.pga");
        let store_dir = dir.path().join("store");
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        db.close().expect("close");
        drop(db);

        let db_s = db_path.to_str().expect("utf8");
        let store_s = store_dir.to_str().expect("utf8");
        let handle = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(40));
            crate::signals::request_shutdown();
        });
        let (e, out, err) = run_cli(&[
            "pgarbor", "--json", "replicate", db_s, "--target", store_s, "--interval", "500",
        ]);
        handle.join().expect("join");
        crate::signals::reset();
        assert_eq!(e, Exit::OK, "err={err}");
        let v: serde_json::Value = serde_json::from_str(out.trim()).expect("json line");
        assert_eq!(v["committed"], true);
        assert_eq!(v["kind"], "base");
    }

    #[test]
    fn replicate_encrypted_container_fails_closed_with_0a000() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("enc.pga");
        let key_path = dir.path().join("enc.key");
        let store_dir = dir.path().join("store");
        std::fs::write(&key_path, format!("{}\n", "ab".repeat(32))).expect("write key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");
        }
        let db_s = db_path.to_str().expect("utf8");
        let key_s = key_path.to_str().expect("utf8");
        let store_s = store_dir.to_str().expect("utf8");

        let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", "--key-file", key_s, db_s]);
        assert_eq!(e, Exit::OK, "err={err}");

        // Without --key-file: still fails closed with 0A000 REPL-OBJSTORE-ENC (exit 8).
        let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
        assert_eq!(e, Exit::UNSUPPORTED, "err={err}");
        assert!(err.contains("0A000"), "err={err}");
        assert!(err.contains("REPL-OBJSTORE-ENC"), "err={err}");

        // With --key-file: also fails closed with 0A000 REPL-OBJSTORE-ENC (exit 8).
        let (e, _, err) = run_cli(&[
            "pgarbor", "--json", "replicate", "--key-file", key_s, db_s, "--target", store_s, "--once",
        ]);
        assert_eq!(e, Exit::UNSUPPORTED, "err={err}");
        assert!(err.contains("0A000"), "err={err}");
        assert!(err.contains("REPL-OBJSTORE-ENC"), "err={err}");
    }

    #[test]
    fn replicate_verify_fails_on_tampered_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("live.pga");
        let store_dir = dir.path().join("store");
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        {
            let mut s = db.session("main", SessionOptions::default()).expect("session");
            s.simple_query("CREATE TABLE t (id int primary key, v text)").expect("ddl");
            s.simple_query("INSERT INTO t VALUES (1, 'hello')").expect("ins");
        }
        db.close().expect("close");
        drop(db);

        let db_s = db_path.to_str().expect("utf8");
        let store_s = store_dir.to_str().expect("utf8");
        let (e, _, err) = run_cli(&["pgarbor", "replicate", db_s, "--target", store_s, "--once"]);
        assert_eq!(e, Exit::OK, "err={err}");

        // Corrupt the first segment file found.
        let seg_dir = store_dir.join("segments");
        let seg_path = std::fs::read_dir(&seg_dir)
            .expect("read segments dir")
            .next()
            .expect("segment")
            .expect("entry")
            .path();
        let mut bytes = std::fs::read(&seg_path).expect("read seg");
        bytes[0] ^= 0xFF;
        std::fs::write(&seg_path, &bytes).expect("corrupt seg");

        let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", "verify", "--target", store_s]);
        assert_eq!(e, Exit::CORRUPT, "err={err}");
    }

    #[test]
    fn replicate_s3_uri_wiring_and_https_fail_closed() {
        use std::collections::BTreeMap;
        use std::io::{BufRead, BufReader, Read};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let ep = format!("http://{}", listener.local_addr().expect("addr"));
        let objs: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut r = BufReader::new(conn.try_clone().expect("clone"));
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 { continue; }
                let mut parts = line.split_whitespace();
                let (m, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
                let mut cl = 0usize;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" { break; }
                    if let Some((k, v)) = h.trim_end().split_once(':') && k.eq_ignore_ascii_case("content-length") {
                        cl = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; cl];
                if cl > 0 { let _ = r.read_exact(&mut body); }
                let mut w = conn;
                match m.as_str() {
                    "PUT" => {
                        objs.lock().expect("lock").insert(path, body);
                        let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                    "HEAD" => match objs.lock().expect("lock").get(&path) {
                        Some(b) => { let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes()); }
                        None => { let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); }
                    },
                    "GET" => match objs.lock().expect("lock").get(&path) {
                        Some(b) => {
                            let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes());
                            let _ = w.write_all(b);
                        }
                        None => { let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); }
                    },
                    _ => {}
                }
            }
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("src.pga");
        let restored = dir.path().join("out.pga");
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        db.session("main", SessionOptions::default()).expect("s").simple_query("CREATE TABLE t(id int); INSERT INTO t VALUES (7)").expect("q");
        db.close().expect("close");
        drop(db);
        let (db_s, out_s) = (db_path.to_str().expect("u"), restored.to_str().expect("u"));
        let target = "s3://cli-test/pfx";
        let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", target, "--endpoint", &ep, "--region", "us-west-2", "--once"]);
        assert_eq!(e, Exit::OK, "err={err}");
        let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "verify", "--target", target, "--endpoint", &ep]);
        assert_eq!(e, Exit::OK, "err={err} out={out}");
        let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", "restore", "--target", target, "--endpoint", &ep, "--to", out_s]);
        assert_eq!(e, Exit::OK, "err={err}");
        let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", "status", "--target", target, "--endpoint", "https://s3.example.com"]);
        assert_eq!(e, Exit::UNSUPPORTED, "err={err}");
        assert!(err.contains("REPL-S3-TLS"), "err={err}");
        let (e, _, err) = run_cli(&["pgarbor", "replicate", "status", "--target", out_s, "--endpoint", &ep]);
        assert_eq!(e, Exit::USAGE, "err={err}");
    }
}
