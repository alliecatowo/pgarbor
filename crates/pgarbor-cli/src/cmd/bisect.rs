//! `pgarbor bisect`: binary search over canonical `H` commit history points to find the first
//! commit where a SQL check fails.
//!
//! Runs against a private temporary clone of the database file (reflink when supported, copy
//! fallback) so the source database is never modified.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pgarbor::{FormatCode, SessionOptions, StatementResult};
use pgarbor_branches::manager::HistoryPoint;
use pgarbor_branches::options::{AtTarget, BranchRef};
use pgarbor_branches::reflink::{clone_file, CloneOutcome};
use pgarbor_common::SqlState;
use serde::Serialize;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths};

/// Arguments for `pgarbor rewind`.
#[derive(clap::Args, Debug)]
pub struct RewindArgs {
    /// Database file.
    pub file: Option<PathBuf>,
    /// Target timestamp (with explicit timezone offset) or LSN (`X/Y`).
    #[arg(long, value_name = "TIME|LSN")]
    pub to: String,
    /// Branch to rewind (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Confirm discarding commits after `--to` (old head is saved as an undo branch).
    #[arg(long)]
    pub confirm: bool,
    /// Name for the undo branch preserving the previous head.
    #[arg(long = "undo-name", value_name = "NAME")]
    pub undo_name: Option<String>,
    #[command(flatten)]
    pub db: DbFlag,
}

/// Arguments for `pgarbor bisect`.
#[derive(clap::Args, Debug)]
pub struct BisectArgs {
    /// Database file.
    pub file: Option<PathBuf>,
    /// SQL query to evaluate at each probed history point.
    #[arg(long, value_name = "SQL")]
    pub sql: String,
    /// Branch to search (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Expected text value of the first column in the first row (if omitted, any SQL error fails).
    #[arg(long, value_name = "VALUE")]
    pub expect: Option<String>,
    /// Lower bound commit sequence (inclusive).
    #[arg(long = "from-seq", value_name = "SEQ")]
    pub from_seq: Option<u64>,
    /// Upper bound commit sequence (inclusive).
    #[arg(long = "to-seq", value_name = "SEQ")]
    pub to_seq: Option<u64>,
    #[command(flatten)]
    pub db: DbFlag,
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Private temporary directory removed on drop (no `tempfile` runtime dependency).
struct PrivateTempDir {
    path: PathBuf,
}

impl PrivateTempDir {
    fn new() -> CliResult<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = base.join(format!("pgarbor-bisect-{pid}-{seq}-{nanos:x}"));
            let res = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().mode(0o700).create(&candidate)
                }
                #[cfg(not(unix))]
                {
                    std::fs::create_dir(&candidate)
                }
            };
            match res {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(CliError::io("could not create temporary directory for bisect", &e));
                }
            }
        }
        Err(CliError::io(
            "could not allocate a unique temporary directory for bisect",
            &std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exhausted unique temp names"),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn clone_for_bisect(src: &Path, dst: &Path) -> CliResult<()> {
    match clone_file(src, dst) {
        Ok(CloneOutcome::Cloned) => Ok(()),
        Ok(CloneOutcome::Unsupported { .. }) => {
            std::fs::copy(src, dst)
                .map_err(|e| CliError::io("could not copy database for bisect", &e))?;
            Ok(())
        }
        Err(e) => {
            // Fall back to copy only if destination does not already exist.
            if e.sqlstate == SqlState(*b"58P02") {
                return Err(CliError::from(e));
            }
            std::fs::copy(src, dst)
                .map_err(|copy_err| CliError::io("could not copy database for bisect", &copy_err))?;
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BisectPoint {
    pub index: usize,
    pub commit_seq: u64,
    pub lsn: String,
    pub time: String,
    pub time_unix_us: i64,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BisectStep {
    pub index: usize,
    pub commit_seq: u64,
    pub lsn: String,
    pub time: String,
    pub kind: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BisectReport {
    pub branch: String,
    pub sql: String,
    pub expect: Option<String>,
    pub total_points: usize,
    pub all_good: bool,
    pub last_good: Option<BisectPoint>,
    pub first_bad: Option<BisectPoint>,
    pub steps: Vec<BisectStep>,
}

fn point_summary(index: usize, p: &HistoryPoint) -> BisectPoint {
    BisectPoint {
        index,
        commit_seq: p.commit_seq.0,
        lsn: AtTarget::format_lsn(p.lsn),
        time: AtTarget::format_timestamp_utc(p.time_unix_us),
        time_unix_us: p.time_unix_us,
        kind: p.kind.clone(),
    }
}

fn format_first_cell(
    session: &pgarbor::Session,
    outputs: &[pgarbor::StatementOutput],
) -> String {
    for out in outputs.iter().rev() {
        if let StatementResult::Rows { columns, rows, .. } = &out.result {
            let Some(first_row) = rows.first() else {
                return "<no rows>".to_string();
            };
            let (Some(col), Some(val)) = (columns.first(), first_row.first()) else {
                return "<no columns>".to_string();
            };
            if matches!(val, pgarbor::Datum::Null) {
                return "NULL".to_string();
            }
            return match session.encode_value(col.value_type(), val, FormatCode::Text) {
                Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                Ok(None) => "NULL".to_string(),
                Err(e) => format!("<format error: {}>", e.message),
            };
        }
    }
    outputs
        .last()
        .map(|o| o.result.tag().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "OK".to_string())
}

fn probe_point(
    db: &pgarbor::Database,
    branch: &str,
    point: &HistoryPoint,
    index: usize,
    step_num: usize,
    sql: &str,
    expect: Option<&str>,
) -> CliResult<BisectStep> {
    let probe_name = format!("pgarbor-bisect-{step_num}");
    db.engine()
        .branches()
        .create_at(&probe_name, &BranchRef::name(branch), &AtTarget::Lsn(point.lsn), true)
        .map_err(CliError::from)?;
    let mut session = db
        .session(&probe_name, SessionOptions::default())
        .map_err(CliError::from)?;
    let (passed, detail) = match session.simple_query(sql) {
        Err(err) => (false, format!("error {}: {}", err.sqlstate.code(), err.message)),
        Ok(outputs) => {
            let observed = format_first_cell(&session, &outputs);
            match expect {
                None => (true, observed),
                Some(expected) if observed == expected => (true, observed),
                Some(expected) => (false, format!("got \"{observed}\", expected \"{expected}\"")),
            }
        }
    };
    drop(session);
    Ok(BisectStep {
        index,
        commit_seq: point.commit_seq.0,
        lsn: AtTarget::format_lsn(point.lsn),
        time: AtTarget::format_timestamp_utc(point.time_unix_us),
        kind: point.kind.clone(),
        passed,
        detail,
    })
}

fn filter_points(
    points: Vec<HistoryPoint>,
    from_seq: Option<u64>,
    to_seq: Option<u64>,
) -> CliResult<Vec<HistoryPoint>> {
    if let (Some(a), Some(b)) = (from_seq, to_seq) {
        if a > b {
            return Err(CliError::usage(format!(
                "--from-seq ({a}) must be <= --to-seq ({b})"
            )));
        }
    }
    Ok(points
        .into_iter()
        .filter(|p| from_seq.is_none_or(|lo| p.commit_seq.0 >= lo))
        .filter(|p| to_seq.is_none_or(|hi| p.commit_seq.0 <= hi))
        .collect())
}

pub fn run(ctx: &mut Ctx, args: &BisectArgs) -> CliResult<Exit> {
    if args.sql.trim().is_empty() {
        return Err(CliError::usage("--sql must not be empty"));
    }
    let path = paths::resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    open::require_exists(&path)?;

    let ro = open::open_database(&path, &open::OpenSpec::read_only())?;
    let branch = match args.branch.as_deref() {
        Some(name) => name.to_string(),
        None => ro
            .list_branches(false)?
            .into_iter()
            .find(|b| b.is_default)
            .map(|b| b.name)
            .ok_or_else(|| CliError::usage("database has no default branch: pass --branch"))?,
    };
    let all_points = ro
        .engine()
        .branches()
        .history_points(&BranchRef::name(&branch))
        .map_err(CliError::from)?;
    let close_ro = ro.close();
    drop(ro);
    close_ro.map_err(CliError::from)?;

    let points = filter_points(all_points, args.from_seq, args.to_seq)?;
    if points.is_empty() {
        return Err(CliError::new(
            Exit::NOT_FOUND,
            format!("no recorded history points found for branch \"{branch}\" in the requested range"),
        ));
    }

    let tmp = PrivateTempDir::new()?;
    let tmp_db_path = tmp.path().join("work.pga");
    clone_for_bisect(&path, &tmp_db_path)?;
    let work_db = open::open_database(&tmp_db_path, &open::OpenSpec::existing())?;

    let report_res = bisect_on_db(
        &work_db,
        &branch,
        &points,
        &args.sql,
        args.expect.as_deref(),
    );
    let close_res = work_db.close();
    drop(work_db);
    drop(tmp);
    let report = report_res?;
    close_res.map_err(CliError::from)?;

    emit_report(ctx, &report, &path)?;
    Ok(Exit::OK)
}

fn bisect_on_db(
    db: &pgarbor::Database,
    branch: &str,
    points: &[HistoryPoint],
    sql: &str,
    expect: Option<&str>,
) -> CliResult<BisectReport> {
    let mut steps = Vec::new();
    let mut hi = points.len() - 1;
    let hi_step = probe_point(db, branch, &points[hi], hi, steps.len(), sql, expect)?;
    let hi_passed = hi_step.passed;
    steps.push(hi_step);

    if hi_passed {
        return Ok(BisectReport {
            branch: branch.to_string(),
            sql: sql.to_string(),
            expect: expect.map(str::to_string),
            total_points: points.len(),
            all_good: true,
            last_good: Some(point_summary(hi, &points[hi])),
            first_bad: None,
            steps,
        });
    }

    if points.len() == 1 {
        return Ok(BisectReport {
            branch: branch.to_string(),
            sql: sql.to_string(),
            expect: expect.map(str::to_string),
            total_points: 1,
            all_good: false,
            last_good: None,
            first_bad: Some(point_summary(0, &points[0])),
            steps,
        });
    }

    let mut lo = 0usize;
    let lo_step = probe_point(db, branch, &points[lo], lo, steps.len(), sql, expect)?;
    let lo_passed = lo_step.passed;
    steps.push(lo_step);

    if !lo_passed {
        return Ok(BisectReport {
            branch: branch.to_string(),
            sql: sql.to_string(),
            expect: expect.map(str::to_string),
            total_points: points.len(),
            all_good: false,
            last_good: None,
            first_bad: Some(point_summary(0, &points[0])),
            steps,
        });
    }

    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        let step = probe_point(db, branch, &points[mid], mid, steps.len(), sql, expect)?;
        let passed = step.passed;
        steps.push(step);
        if passed {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    Ok(BisectReport {
        branch: branch.to_string(),
        sql: sql.to_string(),
        expect: expect.map(str::to_string),
        total_points: points.len(),
        all_good: false,
        last_good: Some(point_summary(lo, &points[lo])),
        first_bad: Some(point_summary(hi, &points[hi])),
        steps,
    })
}

fn emit_report(ctx: &mut Ctx, report: &BisectReport, db_path: &Path) -> CliResult<()> {
    if ctx.json {
        return ctx.emit_json(report);
    }
    ctx.out_line(&format!(
        "bisect branch \"{}\" across {} history points ({} probes)",
        report.branch,
        report.total_points,
        report.steps.len()
    ));
    for step in &report.steps {
        let verdict = if step.passed { "PASS" } else { "FAIL" };
        ctx.out_line(&format!(
            "  [{verdict}] seq {} (LSN {}, {}): {}",
            step.commit_seq, step.lsn, step.time, step.detail
        ));
    }
    if report.all_good {
        ctx.out_line("result: all history points passed");
    } else if let Some(bad) = &report.first_bad {
        ctx.out_line(&format!(
            "first bad: seq {} (LSN {}, {}, kind {})",
            bad.commit_seq, bad.lsn, bad.time, bad.kind
        ));
        if let Some(good) = &report.last_good {
            ctx.out_line(&format!(
                "last good: seq {} (LSN {}, {}, kind {})",
                good.commit_seq, good.lsn, good.time, good.kind
            ));
            ctx.info(&format!(
                "hint: pgarbor rewind {} --branch {} --to {} --confirm",
                db_path.display(),
                report.branch,
                good.lsn
            ));
        } else {
            ctx.out_line("last good: none (oldest retained point already failed)");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::Database;
    use pgarbor_branches::history::commit_seq_to_lsn;
    use pgarbor_branches::record::POSTGRES_DATABASE_OID;
    use pgarbor_common::{CommitSeq, PageId};

    fn run_sql(db: &Database, branch: &str, sql: &str) {
        let mut s = db.session(branch, SessionOptions::default()).expect("session");
        s.simple_query(sql).expect("sql");
    }

    fn record_current_head(db: &Database, branch: &str, time_us: i64) -> CommitSeq {
        let mgr = db.engine().branches();
        let rec = mgr.get(&BranchRef::name(branch)).expect("get branch");
        let seq = rec.head_seq;
        mgr.record_history_point(
            &BranchRef::Id(rec.id),
            HistoryPoint {
                commit_seq: seq,
                lsn: commit_seq_to_lsn(seq),
                time_unix_us: time_us,
                data_root: rec.data_root,
                extra_databases: rec
                    .extra_databases
                    .iter()
                    .map(|d| (d.db_oid, d.root))
                    .collect(),
                kind: "commit".to_string(),
            },
        )
        .expect("record history");
        seq
    }

    #[test]
    fn bisect_finds_exact_first_bad_commit_without_mutating_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("app.pga");
        let db = Database::create(&db_path, pgarbor::OpenOptions::default()).expect("create");
        run_sql(&db, "main", "CREATE TABLE events (id int primary key, status text)");
        let mut expected_bad_seq = CommitSeq(0);
        let mut expected_good_seq = CommitSeq(0);

        for i in 1..=6u64 {
            let status = if i >= 4 { "bad" } else { "ok" };
            run_sql(
                &db,
                "main",
                &format!("INSERT INTO events VALUES ({i}, '{status}')"),
            );
            let seq = record_current_head(&db, "main", (i as i64) * 1_000_000);
            if i == 3 {
                expected_good_seq = seq;
            }
            if i == 4 {
                expected_bad_seq = seq;
            }
        }
        db.close().expect("close");
        drop(db);
        let before_bytes = std::fs::read(&db_path).expect("read before");

        let args = BisectArgs {
            file: Some(db_path.clone()),
            sql: "SELECT count(*) FROM events WHERE status = 'bad'".to_string(),
            branch: Some("main".to_string()),
            expect: Some("0".to_string()),
            from_seq: None,
            to_seq: None,
            db: Default::default(),
        };
        let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let err = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("lock").extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut ctx = Ctx::with_sinks(true, Box::new(Sink(out.clone())), Box::new(Sink(err)));
        let exit = run(&mut ctx, &args).expect("bisect ok");
        assert_eq!(exit, Exit::OK);

        let text = String::from_utf8(out.lock().expect("lock").clone()).expect("utf8");
        let json: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(json["all_good"], false);
        assert_eq!(json["last_good"]["commit_seq"], expected_good_seq.0);
        assert_eq!(json["first_bad"]["commit_seq"], expected_bad_seq.0);
        assert!(json["steps"].as_array().expect("steps").len() <= 5);

        let after_bytes = std::fs::read(&db_path).expect("read after");
        assert_eq!(before_bytes, after_bytes, "bisect must never mutate the source database");
        let _ = (POSTGRES_DATABASE_OID, PageId::NONE);
    }

    #[test]
    fn filter_points_rejects_inverted_range() {
        let err = filter_points(Vec::new(), Some(10), Some(5)).expect_err("inverted");
        assert_eq!(err.exit, Exit::USAGE);
    }

    #[test]
    fn bisect_reports_all_good_when_newest_passes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("good.pga");
        let db = Database::create(&db_path, pgarbor::OpenOptions::default()).expect("create");
        run_sql(&db, "main", "CREATE TABLE t (id int primary key)");
        run_sql(&db, "main", "INSERT INTO t VALUES (1)");
        let seq = record_current_head(&db, "main", 1_000_000);
        let points = db
            .engine()
            .branches()
            .history_points(&BranchRef::name("main"))
            .expect("points");
        let report = bisect_on_db(&db, "main", &points, "SELECT count(*) FROM t", Some("1"))
            .expect("bisect");
        assert!(report.all_good);
        assert!(report.first_bad.is_none());
        assert_eq!(report.last_good.as_ref().map(|p| p.commit_seq), Some(seq.0));
        assert_eq!(report.steps.len(), 1);
        db.close().expect("close");
    }
}
