//! `pgarbor shadow`: execute a SQL script against disposable copy-on-write branches and report
//! divergences (`pgarbor_repl::shadow`) with automatic branch cleanup.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;
use pgarbor::{Database, SessionOptions};
use pgarbor_branches::PurgeFilter;
use pgarbor_common::BranchId;
use pgarbor_repl::shadow::{
    ShadowConfig, ShadowOutcome, ShadowRunner, DEFAULT_MAX_MISMATCHES, DEFAULT_SHADOW_SEED,
};
use serde::Serialize;

use crate::cli::DbFlag;
use crate::cmd::capsule::{exec_and_hash, load_sql_statements, resolve_default_branch};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, require_exists, OpenSpec};
use crate::paths;

#[derive(Args, Debug, Clone)]
pub struct ShadowArgs {
    /// Database `.pga` file (or pass `--db`).
    #[arg(value_name = "FILE")]
    pub file_pos: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Primary branch to compare from (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Source branch to fork the disposable shadow branch from (default: primary branch).
    #[arg(long = "shadow-from", value_name = "NAME")]
    pub shadow_from: Option<String>,
    /// Inline SQL string to execute and compare.
    #[arg(short = 'c', long, value_name = "SQL")]
    pub command: Option<String>,
    /// SQL script file to execute and compare.
    #[arg(short = 'f', long = "file", value_name = "SQL_FILE")]
    pub sql_file: Option<PathBuf>,
    /// Fraction of statements mirrored to the shadow branch (0.0..=1.0).
    #[arg(long = "sample-rate", default_value_t = 1.0, value_name = "RATE")]
    pub sample_rate: f64,
    /// Deterministic PRNG seed for shadow sampling.
    #[arg(long, default_value_t = DEFAULT_SHADOW_SEED, value_name = "SEED")]
    pub seed: u64,
    /// Maximum mismatch records retained in the ring buffer.
    #[arg(long = "max-mismatches", default_value_t = DEFAULT_MAX_MISMATCHES, value_name = "N")]
    pub max_mismatches: usize,
}

#[derive(Debug, Clone, Serialize)]
struct ShadowMismatchJson {
    seq: u64, sql: String, kind: String, primary: String, shadow: String,
    primary_duration_us: u64, shadow_duration_us: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ShadowReportJson {
    primary_branch: String, shadow_from_branch: String, shadow_branch: String,
    shadow_deleted: bool, clean: bool, total_requests: u64, shadowed_requests: u64,
    skipped_requests: u64, matched: u64, mismatched_requests: u64, sqlstate_mismatches: u64,
    row_count_mismatches: u64, hash_mismatches: u64, dropped_mismatches: u64,
    primary_total_us: u64, shadow_total_us: u64, primary_avg_us: f64, shadow_avg_us: f64,
    primary_max_us: u64, shadow_max_us: u64, latency_ratio: f64, sample_rate: f64,
    seed: u64, retained_mismatches: usize, mismatches: Vec<ShadowMismatchJson>,
}

struct ScratchBranch<'a> { db: &'a Database, name: String, id: Option<BranchId>, cleaned: bool }

impl<'a> ScratchBranch<'a> {
    fn create(db: &'a Database, prefix: &str, source_branch: &str) -> CliResult<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let name = format!("{prefix}_{}_{nanos}_{seq}", std::process::id());
        let info = db.create_branch(&name, source_branch).map_err(CliError::from)?;
        Ok(Self { db, name, id: BranchId::parse(&info.id), cleaned: false })
    }

    fn cleanup(&mut self) -> CliResult<()> {
        if self.cleaned { return Ok(()); }
        self.cleaned = true;
        let del_res = self.db.delete_branch(&self.name, true).map_err(CliError::from);
        let target_id = del_res.as_ref().ok().and_then(|i| BranchId::parse(&i.id)).or(self.id);
        let purge_res = target_id
            .map(|bid| self.db.engine().branches().purge_deleted(&PurgeFilter::Id(bid)).map(|_| ()).map_err(CliError::from))
            .unwrap_or(Ok(()));
        del_res?;
        purge_res
    }
}

impl Drop for ScratchBranch<'_> {
    fn drop(&mut self) { if !self.cleaned { let _ = self.cleanup(); } }
}

pub fn run(ctx: &mut Ctx, args: &ShadowArgs) -> CliResult<Exit> {
    let stmts = load_sql_statements(args.command.as_deref(), args.sql_file.as_deref())?;
    let mut runner = ShadowRunner::new(ShadowConfig {
        sample_rate: args.sample_rate, seed: args.seed, max_mismatches: args.max_mismatches,
    }).map_err(CliError::from)?;

    let db_path = paths::resolve_db(args.file_pos.as_deref(), args.db.db.as_deref())?;
    require_exists(&db_path)?;

    let db = open_database(&db_path, &OpenSpec::existing())?;
    let run_res = (|| -> CliResult<ShadowReportJson> {
        let primary_branch = resolve_default_branch(&db, args.branch.as_deref())?;
        let shadow_from_branch = args.shadow_from.clone().unwrap_or_else(|| primary_branch.clone());
        let mut primary_scratch = ScratchBranch::create(&db, "__pgarbor_shadow_p", &primary_branch)?;
        let mut shadow_scratch = ScratchBranch::create(&db, "__pgarbor_shadow_s", &shadow_from_branch)?;
        let shadow_branch_name = shadow_scratch.name.clone();

        let exec_res = (|| -> CliResult<()> {
            let mut primary_sess = db.session(&primary_scratch.name, SessionOptions {
                application_name: "pgarbor shadow primary".into(), ..SessionOptions::default()
            }).map_err(CliError::from)?;
            let mut shadow_sess = db.session(&shadow_scratch.name, SessionOptions {
                application_name: "pgarbor shadow branch".into(), ..SessionOptions::default()
            }).map_err(CliError::from)?;

            for sql in &stmts {
                runner.execute_timed(
                    sql,
                    |q| {
                        let (row_count, sqlstate, sha256_rows, _) = exec_and_hash(&mut primary_sess, q);
                        ShadowOutcome { row_count, sqlstate, sha256_rows }
                    },
                    |q| {
                        let (row_count, sqlstate, sha256_rows, _) = exec_and_hash(&mut shadow_sess, q);
                        ShadowOutcome { row_count, sqlstate, sha256_rows }
                    },
                );
            }
            primary_sess.close();
            shadow_sess.close();
            Ok(())
        })();

        let (p_clean, s_clean) = (primary_scratch.cleanup().is_ok(), shadow_scratch.cleanup().is_ok());
        exec_res?;
        let s = runner.summary();
        let mismatches = runner.mismatches().into_iter().map(|m| ShadowMismatchJson {
            seq: m.seq, sql: m.sql, kind: m.kind.as_str().to_string(), primary: m.primary,
            shadow: m.shadow, primary_duration_us: m.primary_duration_us, shadow_duration_us: m.shadow_duration_us,
        }).collect();

        Ok(ShadowReportJson {
            primary_branch, shadow_from_branch, shadow_branch: shadow_branch_name,
            shadow_deleted: p_clean && s_clean, clean: s.mismatched_requests == 0,
            total_requests: s.total_requests, shadowed_requests: s.shadowed_requests,
            skipped_requests: s.skipped_requests, matched: s.matched,
            mismatched_requests: s.mismatched_requests, sqlstate_mismatches: s.sqlstate_mismatches,
            row_count_mismatches: s.row_count_mismatches, hash_mismatches: s.hash_mismatches,
            dropped_mismatches: s.dropped_mismatches, primary_total_us: s.primary_total_us,
            shadow_total_us: s.shadow_total_us, primary_avg_us: s.primary_avg_us,
            shadow_avg_us: s.shadow_avg_us, primary_max_us: s.primary_max_us,
            shadow_max_us: s.shadow_max_us, latency_ratio: s.latency_ratio,
            sample_rate: s.sample_rate, seed: s.seed, retained_mismatches: s.retained_mismatches,
            mismatches,
        })
    })();
    let close_res = db.close().map_err(CliError::from);
    let report = run_res?;
    close_res?;

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "shadow {} vs {}: {}/{} matched ({} skipped, {} mismatched, latency ratio {:.2}x, cleanup {})",
            report.primary_branch, report.shadow_from_branch, report.matched, report.shadowed_requests,
            report.skipped_requests, report.mismatched_requests, report.latency_ratio,
            if report.shadow_deleted { "ok" } else { "incomplete" },
        ));
        for m in &report.mismatches {
            ctx.out_line(&format!("  seq {} [{}]: primary={}, shadow={} ({})", m.seq, m.kind, m.primary, m.shadow, m.sql));
        }
    }
    Ok(if report.clean { Exit::OK } else { Exit::FAILURE })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::OpenOptions;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.borrow_mut().extend_from_slice(b); Ok(b.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    impl Sink { fn text(&self) -> String { String::from_utf8(self.0.borrow().clone()).expect("utf8") } }

    #[test]
    fn shadow_clean_and_diverged_branches_are_cleaned_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (db_path, script_path) = (dir.path().join("app.pga"), dir.path().join("q.sql"));
        std::fs::write(&script_path, "SELECT id, val FROM t ORDER BY id;\nSELECT count(*) FROM t;\n").expect("script");

        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE t (id int primary key, val text); INSERT INTO t VALUES (1, 'a')").expect("seed");
        s.close();
        db.create_branch("candidate", "main").expect("fork");
        let mut cs = db.session("candidate", SessionOptions::default()).expect("cand session");
        cs.simple_query("INSERT INTO t VALUES (2, 'b')").expect("cand write");
        cs.close(); db.close().expect("close"); drop(db);

        let out = Sink::default();
        let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(Sink::default()));
        let exit = run(&mut ctx, &ShadowArgs {
            file_pos: Some(db_path.clone()), db: DbFlag::default(), branch: Some("main".into()),
            shadow_from: None, command: None, sql_file: Some(script_path.clone()),
            sample_rate: 1.0, seed: 42, max_mismatches: 16,
        }).expect("shadow clean");
        assert_eq!(exit, Exit::OK);
        let j: serde_json::Value = serde_json::from_str(&out.text()).expect("json");
        assert_eq!((j["clean"].as_bool(), j["matched"].as_u64(), j["shadow_deleted"].as_bool()), (Some(true), Some(2), Some(true)));

        let dout = Sink::default();
        let mut dctx = Ctx::with_sinks(true, Box::new(dout.clone()), Box::new(Sink::default()));
        let dexit = run(&mut dctx, &ShadowArgs {
            file_pos: Some(db_path.clone()), db: DbFlag::default(), branch: Some("main".into()),
            shadow_from: Some("candidate".into()), command: None, sql_file: Some(script_path),
            sample_rate: 1.0, seed: 42, max_mismatches: 16,
        }).expect("shadow div");
        assert_eq!(dexit, Exit::FAILURE);
        let dj: serde_json::Value = serde_json::from_str(&dout.text()).expect("json");
        assert_eq!((dj["clean"].as_bool(), dj["mismatched_requests"].as_u64(), dj["shadow_deleted"].as_bool()), (Some(false), Some(2), Some(true)));
        assert!(dj["row_count_mismatches"].as_u64().expect("rc") >= 1 && dj["hash_mismatches"].as_u64().expect("hc") >= 1);

        let db = open_database(&db_path, &OpenSpec::read_only()).expect("reopen");
        let names: Vec<String> = db.list_branches(true).expect("list").into_iter().map(|b| b.name).collect();
        db.close().expect("close"); drop(db);
        assert_eq!(names.len(), 2, "scratch branches leaked: {names:?}");
    }

    #[test]
    fn shadow_rejects_invalid_sample_rate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("app.pga");
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        db.close().expect("close"); drop(db);
        let mut ctx = Ctx::with_sinks(false, Box::new(Sink::default()), Box::new(Sink::default()));
        assert!(run(&mut ctx, &ShadowArgs {
            file_pos: Some(db_path), db: DbFlag::default(), branch: None, shadow_from: None,
            command: Some("SELECT 1".into()), sql_file: None, sample_rate: 1.5, seed: 1, max_mismatches: 8,
        }).is_err());
    }
}
