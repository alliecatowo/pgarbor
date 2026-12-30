//! `pgarbor schema apply`: declaratively reconcile a branch's schema to a desired SQL file.
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use pgarbor::{Database, OpenOptions, SessionOptions};
use pgarbor_branches::PurgeFilter;
use pgarbor_common::BranchId;
use serde::Serialize;

use crate::cli::DbFlag;
use crate::cmd::migrate::MigrationHazard;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths;
use crate::reports::ErrorJson;
use crate::sql_script::{split_script, ItemKind};


#[derive(Subcommand, Debug)]
pub enum SchemaCommand {
    /// Declaratively reconcile a branch's schema to match a desired SQL schema file.
    #[command(after_help = "Examples:\n  pgarbor schema apply app.pga --file schema.sql\n  pgarbor schema apply --db app.pga --file schema.sql --dry-run\n  pgarbor schema apply --db app.pga --file schema.sql --branch main --allow-destructive")]
    Apply(SchemaApplyArgs),
}

#[derive(Args, Debug)]
pub struct SchemaApplyArgs {
    /// Database `.pga` file (or pass `--db`).
    #[arg(value_name = "FILE")]
    pub file_pos: Option<PathBuf>,
    /// Desired schema SQL file.
    #[arg(long = "file", value_name = "SCHEMA_SQL")]
    pub schema_file: PathBuf,
    /// Target branch (default: the database's default branch).
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<String>,
    /// Preview the planned DDL and hazards without modifying the target branch.
    #[arg(long)]
    pub dry_run: bool,
    /// Allow destructive DDL statements (DROP TABLE/COLUMN/TYPE/SCHEMA/TRUNCATE).
    #[arg(long)]
    pub allow_destructive: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SchemaChangeItem { pub kind: &'static str, pub object_type: &'static str, pub name: String, pub details: Vec<String>, pub destructive: bool }
#[derive(Clone, Debug, Serialize)]
pub struct SchemaApplyReport {
    pub branch: String, pub schema_file: String, pub dry_run: bool, pub applied: bool, pub refused: bool,
    pub no_op: bool, pub destructive: bool, pub allow_destructive: bool, pub scratch_branch: Option<String>,
    pub scratch_deleted: bool, pub changes: Vec<SchemaChangeItem>, pub statements: Vec<String>,
    pub destructive_statements: Vec<String>, pub hazards: Vec<MigrationHazard>, pub error: Option<ErrorJson>,
}

impl SchemaApplyReport {
    fn base(branch: &str, args: &SchemaApplyArgs) -> Self {
        Self {
            branch: branch.to_string(), schema_file: args.schema_file.display().to_string(),
            dry_run: args.dry_run, applied: false, refused: false, no_op: false,
            destructive: false, allow_destructive: args.allow_destructive,
            scratch_branch: None, scratch_deleted: true, changes: Vec::new(),
            statements: Vec::new(), destructive_statements: Vec::new(), hazards: Vec::new(), error: None,
        }
    }
    fn with_plan(mut self, plan: SchemaPlan) -> Self {
        self.destructive = plan.destructive;
        self.changes = plan.changes;
        self.statements = plan.statements;
        self.destructive_statements = plan.destructive_statements;
        self.hazards = plan.hazards;
        self
    }
}

pub fn run(ctx: &mut Ctx, cmd: &SchemaCommand) -> CliResult<Exit> {
    match cmd { SchemaCommand::Apply(args) => run_apply(ctx, args) }
}

fn read_desired_sql(path: &Path) -> CliResult<Vec<String>> {
    let raw = std::fs::read_to_string(path).map_err(|e| CliError::io(&format!("could not read schema file {}", path.display()), &e))?;
    if raw.trim().is_empty() { return Err(CliError::usage(format!("schema file {} is empty", path.display()))); }
    let stmts: Vec<String> = split_script(&raw)?.into_iter().filter(|it| matches!(it.kind, ItemKind::Statement)).map(|it| it.text.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if stmts.is_empty() { return Err(CliError::usage(format!("schema file {} contains no SQL statements", path.display()))); }
    Ok(stmts)
}
fn run_apply(ctx: &mut Ctx, args: &SchemaApplyArgs) -> CliResult<Exit> {
    let desired_stmts = read_desired_sql(&args.schema_file)?;
    let db_path = paths::resolve_db(args.file_pos.as_deref(), args.db.db.as_deref())?;
    let db = open_database(&db_path, &OpenSpec::existing())?;
    let target_branch = match &args.branch {
        Some(name) => name.clone(),
        None => db.list_branches(false).map_err(CliError::from)?.into_iter().find(|b| b.is_default).map(|b| b.name).ok_or_else(|| CliError::not_found("database has no default branch"))?,
    };
    let (result, close_res) = (apply_on(ctx, &db, &target_branch, &desired_stmts, args), db.close().map_err(CliError::from));
    let exit = result?;
    close_res?;
    Ok(exit)
}

fn err_json(err: &CliError) -> ErrorJson {
    ErrorJson { sqlstate: err.sqlstate.clone().unwrap_or_default(), message: err.message.clone(), detail: err.detail.clone(), hint: err.hint.clone(), position: None, context: None }
}
fn fail_with_report(ctx: &mut Ctx, mut report: SchemaApplyReport, err: CliError, hint: Option<String>) -> CliResult<Exit> {
    if ctx.json { report.error = Some(err_json(&err)); ctx.emit_json(&report)?; return Ok(Exit::FAILURE); }
    Err(match hint { Some(h) => err.with_hint(h), None => err })
}

fn apply_on(ctx: &mut Ctx, db: &Database, target_branch: &str, desired_stmts: &[String], args: &SchemaApplyArgs) -> CliResult<Exit> {
    // 1. Validate desired schema SQL on a fresh temporary database and introspect both schemas.
    let temp = TempDbGuard::create()?;
    let temp_db = temp.db()?;
    if let Err(err) = exec_statements(temp_db, "main", desired_stmts, "pgarbor schema apply (desired)") {
        return fail_with_report(ctx, SchemaApplyReport::base(target_branch, args), err, None);
    }
    let current_model = introspect_schema(db, target_branch)?;
    let desired_model = introspect_schema(temp_db, "main")?;
    drop(temp);

    // 2. Compute ordered DDL statements and hazard classification.
    let plan = diff_models(&current_model, &desired_model)?;
    if plan.statements.is_empty() {
        let mut report = SchemaApplyReport::base(target_branch, args);
        report.no_op = true;
        if ctx.json { ctx.emit_json(&report)?; } else { ctx.out_line(&format!("schema on branch \"{target_branch}\" is already up to date")); }
        return Ok(Exit::OK);
    }

    // 3. Validate the computed DDL on a temporary CoW scratch branch.
    let mut scratch = ScratchGuard::create(db, target_branch)?;
    let mut report = SchemaApplyReport::base(target_branch, args).with_plan(plan);
    report.scratch_branch = Some(scratch.name.clone());

    if let Err(err) = exec_statements(db, &scratch.name, &report.statements, "pgarbor schema apply (validate)") {
        report.scratch_deleted = scratch.cleanup().is_ok();
        let hint = Some(format!("scratch branch deleted; target branch \"{target_branch}\" was left untouched"));
        return fail_with_report(ctx, report, err, hint);
    }

    // 4. Dry-run: print planned DDL and delete scratch branch without modifying target.
    if args.dry_run {
        report.scratch_deleted = scratch.cleanup().is_ok();
        if ctx.json { ctx.emit_json(&report)?; } else { emit_human_plan(ctx, &report, "dry-run: would apply"); }
        return Ok(Exit::OK);
    }

    // 5. Refuse destructive statements unless --allow-destructive is supplied.
    if report.destructive && !args.allow_destructive {
        report.scratch_deleted = scratch.cleanup().is_ok();
        report.refused = true;
        let msg = format!(
            "refusing {} destructive statement(s) on branch \"{target_branch}\"; pass --allow-destructive to apply",
            report.destructive_statements.len()
        );
        report.error = Some(ErrorJson {
            sqlstate: "P0001".into(), message: msg.clone(), detail: None,
            hint: Some("re-run with --allow-destructive to permit data-dropping DDL".into()),
            position: None, context: None,
        });
        if ctx.json {
            ctx.emit_json(&report)?;
        } else {
            let _ = writeln!(ctx.err, "error: {msg}");
            for stmt in &report.destructive_statements { let _ = writeln!(ctx.err, "  {stmt}"); }
        }
        return Ok(Exit::REFUSED);
    }

    // 6. Apply the validated DDL cleanly on the target branch and delete the scratch branch.
    let apply_res = exec_in_transaction(db, target_branch, &report.statements, "pgarbor schema apply");
    report.scratch_deleted = scratch.cleanup().is_ok();
    if let Err(err) = apply_res {
        return fail_with_report(ctx, report, err, None);
    }
    report.applied = true;
    if ctx.json { ctx.emit_json(&report)?; } else { emit_human_plan(ctx, &report, "applied"); }
    Ok(Exit::OK)
}

fn emit_human_plan(ctx: &mut Ctx, report: &SchemaApplyReport, verb: &str) {
    let tag = if report.destructive { " [destructive]" } else { "" };
    ctx.out_line(&format!("{verb} {} statement(s) on branch \"{}\"{tag}", report.statements.len(), report.branch));
    for stmt in &report.statements { ctx.out_line(&format!("  {stmt}")); }
}

// ----------------------------------------------------------------------------- RAII guards & SQL runners

struct TempDbGuard { db: Option<Database>, dir: std::path::PathBuf }
impl TempDbGuard {
    fn create() -> CliResult<Self> {
        let dir = (0..16).find_map(|_| { let p = std::env::temp_dir().join(unique_id("pgarbor-schema")); let mut b = std::fs::DirBuilder::new(); #[cfg(unix)] { use std::os::unix::fs::DirBuilderExt; b.mode(0o700); } b.create(&p).ok().map(|_| p) }).ok_or_else(|| CliError::internal("could not create unique temp dir for schema apply"))?;
        let db = Database::create(dir.join("desired.pga"), OpenOptions::default()).map_err(|e| { let _ = std::fs::remove_dir_all(&dir); CliError::from(e) })?;
        Ok(Self { db: Some(db), dir })
    }
    fn db(&self) -> CliResult<&Database> { self.db.as_ref().ok_or_else(|| CliError::internal("temp db closed")) }
}
impl Drop for TempDbGuard { fn drop(&mut self) { if let Some(db) = self.db.take() { let _ = db.close(); } let _ = std::fs::remove_dir_all(&self.dir); } }

struct ScratchGuard<'a> { db: &'a Database, name: String, id: Option<BranchId>, cleaned: bool }
impl<'a> ScratchGuard<'a> {
    fn create(db: &'a Database, source_branch: &str) -> CliResult<Self> {
        let name = unique_id("__pgarbor_schema_apply");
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
impl Drop for ScratchGuard<'_> { fn drop(&mut self) { if !self.cleaned { let _ = self.cleanup(); } } }

fn unique_id(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{prefix}_{}_{nanos}_{seq}", std::process::id())
}

fn exec_statements(db: &Database, branch: &str, stmts: &[String], app: &str) -> CliResult<()> {
    let mut s = db.session(branch, SessionOptions { application_name: app.into(), ..SessionOptions::default() }).map_err(CliError::from)?;
    let mut err_out = None;
    for stmt in stmts {
        if let Some(err) = s.simple_query_raw(stmt).error {
            err_out = Some(CliError::from(err).with_hint(format!("failed statement: {stmt}")));
            break;
        }
    }
    s.close();
    err_out.map_or(Ok(()), Err)
}

fn exec_in_transaction(db: &Database, branch: &str, stmts: &[String], app: &str) -> CliResult<()> {
    let mut s = db.session(branch, SessionOptions { application_name: app.into(), ..SessionOptions::default() }).map_err(CliError::from)?;
    let mut err_out = s.simple_query_raw("BEGIN").error.map(CliError::from);
    if err_out.is_none() {
        for stmt in stmts {
            if let Some(err) = s.simple_query_raw(stmt).error {
                let _ = s.simple_query_raw("ROLLBACK");
                err_out = Some(CliError::from(err).with_hint(format!("failed statement: {stmt}")));
                break;
            }
        }
    }
    if err_out.is_none()
        && let Some(err) = s.simple_query_raw("COMMIT").error {
            let _ = s.simple_query_raw("ROLLBACK");
            err_out = Some(CliError::from(err));
        }
    s.close();
    err_out.map_or(Ok(()), Err)
}

#[path = "schema_diff.rs"]
mod diff;
use diff::{diff_models, introspect_schema, SchemaPlan};
#[cfg(test)]
use diff::{is_destructive_stmt, FunctionModel, SchemaModel};

// ----------------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_db(dir: &TempDir, init_sql: &str) -> PathBuf {
        let path = dir.path().join("app.pga");
        let db = Database::create(&path, OpenOptions::default()).expect("create db");
        if !init_sql.trim().is_empty() { exec_statements(&db, "main", &[init_sql.to_string()], "test").expect("init sql"); }
        db.close().expect("close");
        path
    }

    fn write_schema(dir: &TempDir, name: &str, sql: &str) -> PathBuf {
        let p = dir.path().join(name);
        std::fs::write(&p, sql).expect("write schema");
        p
    }

    fn run_cmd(db_path: &Path, schema_path: &Path, dry_run: bool, allow_destructive: bool, json: bool) -> (Exit, String, String) {
        use std::cell::RefCell;
        use std::rc::Rc;
        #[derive(Clone, Default)]
        struct Shared(Rc<RefCell<Vec<u8>>>);
        impl std::io::Write for Shared {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.borrow_mut().extend_from_slice(b); Ok(b.len()) }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let (out, err) = (Shared::default(), Shared::default());
        let mut ctx = Ctx::with_sinks(json, Box::new(out.clone()), Box::new(err.clone()));
        let args = SchemaApplyArgs { file_pos: Some(db_path.to_path_buf()), schema_file: schema_path.to_path_buf(), branch: None, dry_run, allow_destructive, db: DbFlag::default() };
        let exit = run_apply(&mut ctx, &args).expect("apply exit");
        let o = String::from_utf8(out.0.borrow().clone()).unwrap();
        let e = String::from_utf8(err.0.borrow().clone()).unwrap();
        (exit, o, e)
    }

    #[test]
    fn additive_and_idempotent_noop_apply() {
        let dir = TempDir::new().unwrap();
        let db_path = make_db(&dir, "CREATE TABLE users (id integer PRIMARY KEY, name text NOT NULL);");
        let v2 = write_schema(&dir, "v2.sql", "CREATE TABLE users (id integer PRIMARY KEY, name text NOT NULL, email text);\nCREATE INDEX users_email_idx ON users (email);\nCREATE TABLE posts (id integer PRIMARY KEY, user_id integer REFERENCES users(id));\n");
        let (exit, out, _) = run_cmd(&db_path, &v2, false, false, false);
        assert_eq!(exit, Exit::OK, "out={out}");
        assert!(out.contains("applied"));
        let (exit2, out2, _) = run_cmd(&db_path, &v2, false, false, false);
        assert_eq!(exit2, Exit::OK);
        assert!(out2.contains("already up to date"), "out2={out2}");
    }

    #[test]
    fn dry_run_leaves_target_unchanged() {
        let dir = TempDir::new().unwrap();
        let db_path = make_db(&dir, "CREATE TABLE t (id integer PRIMARY KEY);");
        let s = write_schema(&dir, "s.sql", "CREATE TABLE t (id integer PRIMARY KEY, note text);");
        let (exit, out, _) = run_cmd(&db_path, &s, true, false, false);
        assert_eq!(exit, Exit::OK);
        assert!(out.contains("dry-run") && out.contains("ADD COLUMN"), "out={out}");
        let db = open_database(&db_path, &OpenSpec::read_only()).unwrap();
        assert!(!introspect_schema(&db, "main").unwrap().tables[&("public".into(), "t".into())].columns.contains_key("note"));
        assert_eq!(db.list_branches(true).unwrap().len(), 1);
        db.close().unwrap();
    }

    #[test]
    fn destructive_drop_refused_then_allowed() {
        let dir = TempDir::new().unwrap();
        let db_path = make_db(&dir, "CREATE TABLE a (id integer PRIMARY KEY, drop_me text); CREATE TABLE b (id integer PRIMARY KEY);");
        let s = write_schema(&dir, "s.sql", "CREATE TABLE a (id integer PRIMARY KEY);");
        let (exit, _, err) = run_cmd(&db_path, &s, false, false, false);
        assert_eq!(exit, Exit::REFUSED);
        assert!(err.contains("destructive") && (err.contains("DROP TABLE") || err.contains("DROP COLUMN")), "err={err}");

        let db = open_database(&db_path, &OpenSpec::read_only()).unwrap();
        let m = introspect_schema(&db, "main").unwrap();
        assert!(m.tables.contains_key(&("public".into(), "b".into())) && m.tables[&("public".into(), "a".into())].columns.contains_key("drop_me"));
        assert_eq!(db.list_branches(true).unwrap().len(), 1);
        db.close().unwrap();
        drop(db);

        let (exit2, out2, _) = run_cmd(&db_path, &s, false, true, true);
        assert_eq!(exit2, Exit::OK, "out2={out2}");
        let v: serde_json::Value = serde_json::from_str(&out2).unwrap();
        assert_eq!(v["applied"], true);
        assert_eq!(v["destructive"], true);
        assert_eq!(v["scratch_deleted"], true);
        let db = open_database(&db_path, &OpenSpec::read_only()).unwrap();
        let m = introspect_schema(&db, "main").unwrap();
        assert!(!m.tables.contains_key(&("public".into(), "b".into())) && !m.tables[&("public".into(), "a".into())].columns.contains_key("drop_me"));
        db.close().unwrap();
    }

    #[test]
    fn invalid_desired_sql_leaves_target_untouched() {
        let dir = TempDir::new().unwrap();
        let db_path = make_db(&dir, "CREATE TABLE keep (id integer PRIMARY KEY);");
        let bad = write_schema(&dir, "bad.sql", "CREATE TABLE broken (id integer,");
        let (exit, out, _) = run_cmd(&db_path, &bad, false, false, true);
        assert_eq!(exit, Exit::FAILURE);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["applied"], false);
        assert_eq!(v["scratch_deleted"], true);
        assert!(v["error"].is_object());
        let db = open_database(&db_path, &OpenSpec::read_only()).unwrap();
        assert!(introspect_schema(&db, "main").unwrap().tables.contains_key(&("public".into(), "keep".into())));
        assert_eq!(db.list_branches(true).unwrap().len(), 1);
        db.close().unwrap();
    }

    #[test]
    fn json_output_and_empty_or_missing_file() {
        let dir = TempDir::new().unwrap();
        let db_path = make_db(&dir, "CREATE TABLE t (id integer PRIMARY KEY);");
        let same = write_schema(&dir, "same.sql", "CREATE TABLE t (id integer PRIMARY KEY);");
        let (exit, out, _) = run_cmd(&db_path, &same, false, false, true);
        assert_eq!(exit, Exit::OK);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!((v["no_op"].as_bool(), v["applied"].as_bool(), v["destructive"].as_bool()), (Some(true), Some(false), Some(false)));
        let empty = write_schema(&dir, "empty.sql", "   -- only comment\n");
        assert!(read_desired_sql(&empty).is_err() && read_desired_sql(&dir.path().join("missing.sql")).is_err());
    }

    #[test]
    fn drop_sequence_is_destructive_and_drop_function_quotes_idents() {
        assert!(is_destructive_stmt("DROP SEQUENCE public.my_seq;") && is_destructive_stmt("DROP  MATERIALIZED\n  VIEW public.mv;"));
        assert!(is_destructive_stmt("DROP\n\tTABLE public.t;") && is_destructive_stmt("ALTER TABLE t DROP\nCOLUMN c;"));
        let mut cur = SchemaModel::default();
        cur.functions.insert("MySchema.my fn(integer)".into(), FunctionModel { is_proc: false, drop_sig: "\"MySchema\".\"my fn\"(integer)".into(), def_sql: String::new() });
        let plan = diff_models(&cur, &SchemaModel::default()).unwrap();
        assert_eq!(plan.statements, vec!["DROP FUNCTION \"MySchema\".\"my fn\"(integer);"]);
    }
}
