//! `pgarbor capsule <record|replay>`: record and replay deterministic JSONL Time-Capsule SQL
//! workloads (`pgarbor_repl::capsule`).
use std::collections::BTreeMap;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use clap::{Args, Subcommand};
use pgarbor::{Database, FormatCode, Session, SessionOptions, StatementResult};
use pgarbor_repl::capsule::{hash_rows, replay_capsule_file, CapsuleEvent, CapsuleWriter, ReplayOutcome};
use serde::Serialize;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, require_exists, OpenSpec};
use crate::paths;
use crate::sql_script::{split_script, ItemKind};

#[derive(Subcommand, Debug)]
pub enum CapsuleCommand {
    /// Execute SQL and record a deterministic JSONL Time-Capsule stream.
    #[command(after_help = "Examples:\n  pgarbor capsule record app.pga -c 'SELECT 1' -o cap.jsonl\n  pgarbor capsule record app.pga -f workload.sql -o cap.jsonl --redact")]
    Record(CapsuleRecordArgs),
    /// Replay a JSONL Time-Capsule stream and report outcome divergences.
    #[command(after_help = "Examples:\n  pgarbor capsule replay cap.jsonl --db app.pga\n  pgarbor --json capsule replay cap.jsonl --db app.pga --branch main")]
    Replay(CapsuleReplayArgs),
}

#[derive(Args, Debug, Clone)]
pub struct CapsuleRecordArgs {
    /// Database `.pga` file (or pass `--db`).
    #[arg(value_name = "FILE")]
    pub file_pos: Option<PathBuf>,
    #[command(flatten)]
    pub db: DbFlag,
    /// Branch to execute against (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Inline SQL string to execute and record.
    #[arg(short = 'c', long, value_name = "SQL")]
    pub command: Option<String>,
    /// SQL script file to execute and record.
    #[arg(short = 'f', long = "file", value_name = "SQL_FILE")]
    pub sql_file: Option<PathBuf>,
    /// Output JSONL capsule file path.
    #[arg(short = 'o', long = "out", value_name = "CAPSULE.jsonl")]
    pub out: PathBuf,
    /// Redact PII and secrets in SQL literals and recorded params.
    #[arg(long)]
    pub redact: bool,
    /// Session identifier recorded on each capsule event.
    #[arg(long, default_value = "cli", value_name = "ID")]
    pub session_id: String,
    /// Overwrite an existing output capsule file.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CapsuleReplayArgs {
    /// Input JSONL capsule file path.
    #[arg(value_name = "CAPSULE.jsonl")]
    pub capsule: PathBuf,
    #[command(flatten)]
    pub db: DbFlag,
    /// Override the recorded branch for every replayed event.
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RecordReportJson {
    out: String, branch: String, session_id: String, events_written: u64, redacted: bool, errors: u64,
}

#[derive(Debug, Clone, Serialize)]
struct MismatchJson {
    seq: u64, branch: String, sql: String, kind: String, expected: String, actual: String,
}

#[derive(Debug, Clone, Serialize)]
struct ReplayReportJson {
    capsule: String, clean: bool, total: u64, matched: u64, sqlstate_mismatches: u64,
    row_count_mismatches: u64, hash_mismatches: u64, mismatches: Vec<MismatchJson>,
}

pub fn run(ctx: &mut Ctx, cmd: &CapsuleCommand) -> CliResult<Exit> {
    match cmd {
        CapsuleCommand::Record(args) => run_record(ctx, args),
        CapsuleCommand::Replay(args) => run_replay(ctx, args),
    }
}

pub(crate) fn load_sql_statements(command: Option<&str>, sql_file: Option<&Path>) -> CliResult<Vec<String>> {
    let raw = match (command, sql_file) {
        (Some(_), Some(_)) => return Err(CliError::usage("pass either -c/--command or -f/--file, not both")),
        (Some(sql), None) => sql.to_string(),
        (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
            CliError::io(&format!("could not read SQL file \"{}\"", path.display()), &e)
        })?,
        (None, None) => return Err(CliError::usage("pass SQL with -c/--command or -f/--file")),
    };
    let stmts: Vec<String> = split_script(&raw)?
        .into_iter()
        .filter(|item| matches!(item.kind, ItemKind::Statement))
        .map(|item| item.text.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if stmts.is_empty() {
        return Err(CliError::usage("no SQL statements found in input"));
    }
    Ok(stmts)
}

pub(crate) fn resolve_default_branch(db: &Database, explicit: Option<&str>) -> CliResult<String> {
    match explicit {
        Some(name) => Ok(name.to_string()),
        None => db.list_branches(false).map_err(CliError::from)?.into_iter()
            .find(|b| b.is_default).map(|b| b.name)
            .ok_or_else(|| CliError::not_found("database has no default branch: pass --branch")),
    }
}

pub(crate) fn exec_and_hash(session: &mut Session, sql: &str) -> (u64, Option<String>, String, u64) {
    let start = Instant::now();
    let res = session.simple_query(sql);
    let duration_us = start.elapsed().as_micros().min(u64::MAX as u128) as u64;
    match res {
        Err(err) => (0, Some(err.sqlstate.code().to_string()), hash_rows(&[]), duration_us),
        Ok(outputs) => {
            let mut rows_text = Vec::new();
            if let Some(StatementResult::Rows { columns, rows, .. }) = outputs.iter().rev()
                .find_map(|o| match &o.result { r @ StatementResult::Rows { .. } => Some(r), _ => None })
            {
                rows_text.reserve(rows.len());
                for row in rows {
                    let mut encoded = Vec::with_capacity(row.len());
                    for (col, val) in columns.iter().zip(row.iter()) {
                        encoded.push(match session.encode_value(col.value_type(), val, FormatCode::Text) {
                            Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                            Ok(None) => "\\N".to_string(),
                            Err(e) => format!("<format error: {}>", e.message),
                        });
                    }
                    rows_text.push(encoded);
                }
            }
            (rows_text.len() as u64, None, hash_rows(&rows_text), duration_us)
        }
    }
}

fn check_out_path(out: &Path, force: bool) -> CliResult<()> {
    if out.exists() && !force {
        return Err(CliError::new(Exit::EXISTS, format!("output file \"{}\" already exists", out.display()))
            .with_hint("pass --force to overwrite it"));
    }
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(CliError::not_found(format!("output directory \"{}\" does not exist", parent.display())));
    }
    Ok(())
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn create_temp_sibling(parent: &Path, out: &Path) -> CliResult<(PathBuf, std::fs::File)> {
    let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "capsule.jsonl".into());
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.cap.{pid}.{seq}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(CliError::io(&format!("could not create temp file \"{}\"", candidate.display()), &e)),
        }
    }
    Err(CliError::internal("could not allocate unique temp file for capsule record"))
}

fn run_record(ctx: &mut Ctx, args: &CapsuleRecordArgs) -> CliResult<Exit> {
    let stmts = load_sql_statements(args.command.as_deref(), args.sql_file.as_deref())?;
    check_out_path(&args.out, args.force)?;
    let db_path = paths::resolve_db(args.file_pos.as_deref(), args.db.db.as_deref())?;
    require_exists(&db_path)?;

    let db = open_database(&db_path, &OpenSpec::existing())?;
    let branch = match resolve_default_branch(&db, args.branch.as_deref()) {
        Ok(b) => b,
        Err(err) => { let _ = db.close(); return Err(err); }
    };
    let parent = args.out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let (tmp_out, tmp_file) = match create_temp_sibling(parent, &args.out) {
        Ok(res) => res,
        Err(err) => { let _ = db.close(); return Err(err); }
    };

    let record_res = (|| -> CliResult<(u64, u64)> {
        let mut session = db.session(&branch, SessionOptions {
            application_name: "pgarbor capsule record".into(), ..SessionOptions::default()
        }).map_err(CliError::from)?;
        let mut writer = CapsuleWriter::new(BufWriter::new(tmp_file), args.redact);
        let mut errors = 0u64;
        for sql in &stmts {
            let (row_count, sqlstate, sha256_rows, duration_us) = exec_and_hash(&mut session, sql);
            if sqlstate.is_some() { errors += 1; }
            writer.record_event(CapsuleEvent {
                seq: 0, ts_unix_ms: crate::humanize::now_unix_ms(), session_id: args.session_id.clone(),
                branch: branch.clone(), sql: sql.clone(), params: Vec::new(), row_count, sqlstate,
                duration_us, sha256_rows,
            }).map_err(CliError::from)?;
        }
        writer.flush().map_err(CliError::from)?;
        let written = writer.events_written();
        session.close();
        Ok((written, errors))
    })();
    let close_res = db.close().map_err(CliError::from);
    let (events_written, errors) = match record_res {
        Ok(res) => res,
        Err(err) => { let _ = std::fs::remove_file(&tmp_out); return Err(err); }
    };
    close_res?;
    if let Err(err) = std::fs::rename(&tmp_out, &args.out) {
        let _ = std::fs::remove_file(&tmp_out);
        return Err(CliError::io(&format!("could not write capsule file \"{}\"", args.out.display()), &err));
    }

    let report = RecordReportJson {
        out: args.out.display().to_string(), branch, session_id: args.session_id.clone(),
        events_written, redacted: args.redact, errors,
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "recorded {} event(s) on branch \"{}\" -> {}{} ({} error(s))",
            report.events_written, report.branch, report.out,
            if report.redacted { " [redacted]" } else { "" }, report.errors,
        ));
    }
    Ok(Exit::OK)
}

fn run_replay(ctx: &mut Ctx, args: &CapsuleReplayArgs) -> CliResult<Exit> {
    require_exists(&args.capsule)?;
    let db_path = paths::resolve_db(None, args.db.db.as_deref())?;
    require_exists(&db_path)?;

    let db = open_database(&db_path, &OpenSpec::existing())?;
    let mut sessions: BTreeMap<String, Session> = BTreeMap::new();
    let mut session_err: Option<CliError> = None;

    let replay_res = replay_capsule_file(&args.capsule, |ev| {
        let err_outcome = || ReplayOutcome { row_count: 0, sqlstate: Some("XX000".into()), sha256_rows: hash_rows(&[]) };
        if session_err.is_some() { return err_outcome(); }
        let branch = args.branch.as_deref().unwrap_or(&ev.branch);
        if !sessions.contains_key(branch) {
            match db.session(branch, SessionOptions { application_name: "pgarbor capsule replay".into(), ..SessionOptions::default() }) {
                Ok(s) => { sessions.insert(branch.to_string(), s); }
                Err(err) => { session_err = Some(CliError::from(err)); return err_outcome(); }
            }
        }
        let Some(session) = sessions.get_mut(branch) else { return err_outcome(); };
        let (row_count, sqlstate, sha256_rows, _) = exec_and_hash(session, &ev.sql);
        ReplayOutcome { row_count, sqlstate, sha256_rows }
    });
    for (_, s) in sessions { s.close(); }
    let close_res = db.close().map_err(CliError::from);
    if let Some(err) = session_err { return Err(err); }
    let report_raw = replay_res.map_err(CliError::from)?;
    close_res?;

    let clean = report_raw.is_clean();
    let report = ReplayReportJson {
        capsule: args.capsule.display().to_string(), clean, total: report_raw.total,
        matched: report_raw.matched, sqlstate_mismatches: report_raw.sqlstate_mismatches,
        row_count_mismatches: report_raw.row_count_mismatches, hash_mismatches: report_raw.hash_mismatches,
        mismatches: report_raw.mismatches.into_iter().map(|m| MismatchJson {
            seq: m.seq, branch: m.branch, sql: m.sql, kind: m.kind.as_str().to_string(),
            expected: m.expected, actual: m.actual,
        }).collect(),
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "replayed {}: {}/{} matched ({} sqlstate, {} row_count, {} hash mismatch(es))",
            report.capsule, report.matched, report.total, report.sqlstate_mismatches,
            report.row_count_mismatches, report.hash_mismatches,
        ));
        for m in &report.mismatches {
            ctx.out_line(&format!("  seq {} [{}] {}: expected {}, got {} ({})", m.seq, m.branch, m.kind, m.expected, m.actual, m.sql));
        }
    }
    Ok(if clean { Exit::OK } else { Exit::FAILURE })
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
    fn capsule_record_replay_clean_and_diverged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (db_path, cap_path, cap2) = (dir.path().join("app.pga"), dir.path().join("cap.jsonl"), dir.path().join("cap2.jsonl"));
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE t (id int primary key, note text); INSERT INTO t VALUES (1, 'ok')").expect("seed");
        s.close(); db.close().expect("close"); drop(db);

        let (out, err) = (Sink::default(), Sink::default());
        let mut ctx = Ctx::with_sinks(true, Box::new(out.clone()), Box::new(err));
        let exit = run_record(&mut ctx, &CapsuleRecordArgs {
            file_pos: Some(db_path.clone()), db: DbFlag::default(), branch: None,
            command: Some("SELECT id, note FROM t ORDER BY id; SELECT 'alice@example.com' AS mail;".into()),
            sql_file: None, out: cap_path.clone(), redact: true, session_id: "test-sess".into(), force: false,
        }).expect("record");
        assert_eq!(exit, Exit::OK);
        let rec_json: serde_json::Value = serde_json::from_str(&out.text()).expect("json");
        assert_eq!((rec_json["events_written"].as_u64(), rec_json["redacted"].as_bool()), (Some(2), Some(true)));
        let raw_cap = std::fs::read_to_string(&cap_path).expect("read cap");
        assert!(raw_cap.contains("[REDACTED_EMAIL]") && !raw_cap.contains("alice@example.com"));

        let mut c2 = Ctx::with_sinks(true, Box::new(Sink::default()), Box::new(Sink::default()));
        run_record(&mut c2, &CapsuleRecordArgs {
            file_pos: Some(db_path.clone()), db: DbFlag::default(), branch: Some("main".into()),
            command: Some("SELECT id, note FROM t ORDER BY id".into()),
            sql_file: None, out: cap2.clone(), redact: false, session_id: "s2".into(), force: false,
        }).expect("record2");

        let ro = Sink::default();
        let mut rctx = Ctx::with_sinks(true, Box::new(ro.clone()), Box::new(Sink::default()));
        let rexit = run_replay(&mut rctx, &CapsuleReplayArgs {
            capsule: cap2.clone(), db: DbFlag { db: Some(db_path.clone()) }, branch: None,
        }).expect("replay");
        assert_eq!(rexit, Exit::OK);
        let rep: serde_json::Value = serde_json::from_str(&ro.text()).expect("json");
        assert_eq!((rep["clean"].as_bool(), rep["matched"].as_u64()), (Some(true), Some(1)));

        let db = Database::open(&db_path, OpenOptions::default()).expect("reopen");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("UPDATE t SET note = 'changed' WHERE id = 1").expect("mutate");
        s.close(); db.close().expect("close"); drop(db);

        let do_out = Sink::default();
        let mut dctx = Ctx::with_sinks(true, Box::new(do_out.clone()), Box::new(Sink::default()));
        let dexit = run_replay(&mut dctx, &CapsuleReplayArgs {
            capsule: cap2, db: DbFlag { db: Some(db_path) }, branch: None,
        }).expect("replay div");
        assert_eq!(dexit, Exit::FAILURE);
        let drep: serde_json::Value = serde_json::from_str(&do_out.text()).expect("json");
        assert_eq!((drep["clean"].as_bool(), drep["hash_mismatches"].as_u64()), (Some(false), Some(1)));
    }
}
