//! `pgarbor schema apply`: declaratively reconcile a branch's schema to a desired SQL file.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_branches::PurgeFilter;
use pgarbor_common::BranchId;
use serde::Serialize;

use crate::cli::DbFlag;
use crate::cmd::dump::{quote_ident, quote_literal, required, text_rows};
use crate::cmd::migrate::{analyze_migration_hazards, MigrationHazard};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{open_database, OpenSpec};
use crate::paths;
use crate::reports::ErrorJson;
use crate::sql_script::{split_script, ItemKind};

const SYS_SCHEMAS: &str = "('pg_catalog', 'information_schema', 'pg_toast')";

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
    if err_out.is_none() {
        if let Some(err) = s.simple_query_raw("COMMIT").error {
            let _ = s.simple_query_raw("ROLLBACK");
            err_out = Some(CliError::from(err));
        }
    }
    s.close();
    err_out.map_or(Ok(()), Err)
}

// ----------------------------------------------------------------------------- schema model & introspection

#[derive(Default)]
struct SchemaModel {
    schemas: BTreeSet<String>,
    types: BTreeMap<(String, String), TypeModel>,
    sequences: BTreeMap<(String, String), SequenceModel>,
    tables: BTreeMap<(String, String), TableModel>,
    views: BTreeMap<(String, String), ViewModel>,
    functions: BTreeMap<String, FunctionModel>,
}
#[derive(Clone, PartialEq, Eq)]
struct TypeModel { kind: String, create_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct SequenceModel { data_type: String, start: String, increment: String, min: String, max: String, cache: String, cycle: bool }
#[derive(Clone, Default)]
struct TableModel {
    columns: BTreeMap<String, ColumnModel>,
    column_order: Vec<String>,
    constraints: BTreeMap<String, ConstraintModel>,
    indexes: BTreeMap<String, IndexModel>,
}
#[derive(Clone, PartialEq, Eq)]
struct ColumnModel { type_sql: String, not_null: bool, default_expr: Option<String>, identity: String, generated: String }
#[derive(Clone, PartialEq, Eq)]
struct ConstraintModel { contype: String, def_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct IndexModel { schema: String, name: String, def_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct ViewModel { is_mat: bool, def_sql: String }
#[derive(Clone, PartialEq, Eq)]
struct FunctionModel { is_proc: bool, drop_sig: String, def_sql: String }

fn introspect_schema(db: &Database, branch: &str) -> CliResult<SchemaModel> {
    let mut s = db.session(branch, SessionOptions { application_name: "pgarbor schema introspect".into(), ..SessionOptions::default() }).map_err(CliError::from)?;
    let res = introspect_on_session(&mut s);
    s.close();
    res
}

fn introspect_on_session(s: &mut Session) -> CliResult<SchemaModel> {
    let mut model = SchemaModel::default();
    let ns_filter = format!("n.nspname NOT IN {SYS_SCHEMAS} AND n.nspname NOT LIKE 'pg_temp_%' AND n.nspname NOT LIKE 'pg_toast_temp_%'");

    for r in text_rows(s, &format!("SELECT n.nspname FROM pg_namespace n WHERE {ns_filter} ORDER BY 1"))? {
        model.schemas.insert(required(&r, 0)?.to_string());
    }
    let type_sql = format!(
        "SELECT n.nspname, t.typname, t.oid, t.typtype, format_type(t.typbasetype, t.typtypmod), t.typdefault, t.typnotnull, t.typrelid \
         FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace LEFT JOIN pg_class c ON c.oid=t.typrelid \
         WHERE {ns_filter} AND t.typtype IN ('e','d','c') AND (t.typtype <> 'c' OR c.relkind='c') ORDER BY 1, 2"
    );
    for r in text_rows(s, &type_sql)? {
        let (sc, nm, oid, kind) = (required(&r, 0)?.to_string(), required(&r, 1)?.to_string(), required(&r, 2)?, required(&r, 3)?.to_string());
        let qn = format_qname(&sc, &nm)?;
        let create_sql = match kind.as_str() {
            "e" => {
                let labels = text_rows(s, &format!("SELECT enumlabel FROM pg_enum WHERE enumtypid={oid} ORDER BY enumsortorder"))?;
                let vals = labels.iter().map(|l| quote_literal(required(l, 0)?)).collect::<CliResult<Vec<_>>>()?;
                format!("CREATE TYPE {qn} AS ENUM ({});", vals.join(", "))
            }
            "d" => {
                let mut ddl = format!("CREATE DOMAIN {qn} AS {}", required(&r, 4)?);
                if let Some(def) = r.get(5).and_then(Option::as_deref) { ddl.push_str(&format!(" DEFAULT {def}")); }
                if required(&r, 6)? == "t" { ddl.push_str(" NOT NULL"); }
                for c in text_rows(s, &format!("SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid={oid} ORDER BY oid"))? {
                    ddl.push_str(&format!(" CONSTRAINT {} {}", quote_ident(required(&c, 0)?)?, required(&c, 1)?));
                }
                ddl.push(';');
                ddl
            }
            _ => {
                let relid = required(&r, 7)?;
                let attrs = text_rows(s, &format!("SELECT attname, format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid={relid} AND attnum>0 AND NOT attisdropped ORDER BY attnum"))?;
                let fields = attrs.iter().map(|a| Ok(format!("{} {}", quote_ident(required(a, 0)?)?, required(a, 1)?))).collect::<CliResult<Vec<_>>>()?;
                format!("CREATE TYPE {qn} AS ({});", fields.join(", "))
            }
        };
        model.types.insert((sc, nm), TypeModel { kind, create_sql });
    }

    let seq_sql = format!(
        "SELECT n.nspname, c.relname, format_type(q.seqtypid, NULL), q.seqstart, q.seqincrement, q.seqmin, q.seqmax, q.seqcache, q.seqcycle \
         FROM pg_sequence q JOIN pg_class c ON c.oid=q.seqrelid JOIN pg_namespace n ON n.oid=c.relnamespace \
         WHERE {ns_filter} AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid=1259 AND d.objid=c.oid AND d.deptype IN ('a','i')) ORDER BY 1, 2"
    );
    for r in text_rows(s, &seq_sql)? {
        model.sequences.insert(
            (required(&r, 0)?.to_string(), required(&r, 1)?.to_string()),
            SequenceModel {
                data_type: required(&r, 2)?.to_string(), start: required(&r, 3)?.to_string(),
                increment: required(&r, 4)?.to_string(), min: required(&r, 5)?.to_string(),
                max: required(&r, 6)?.to_string(), cache: required(&r, 7)?.to_string(), cycle: required(&r, 8)? == "t",
            },
        );
    }

    for r in text_rows(s, &format!("SELECT c.oid, n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE {ns_filter} AND c.relkind IN ('r','p') ORDER BY 2, 3"))? {
        let (oid, sc, nm) = (required(&r, 0)?, required(&r, 1)?.to_string(), required(&r, 2)?.to_string());
        let mut table = TableModel::default();
        let col_q = format!(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated \
             FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum \
             WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"
        );
        for c in text_rows(s, &col_q)? {
            let cname = required(&c, 0)?.to_string();
            table.column_order.push(cname.clone());
            table.columns.insert(cname, ColumnModel {
                type_sql: required(&c, 1)?.to_string(),
                not_null: required(&c, 2)? == "t",
                default_expr: c.get(3).and_then(Option::as_deref).map(str::to_string),
                identity: c.get(4).and_then(Option::as_deref).unwrap_or("").to_string(),
                generated: c.get(5).and_then(Option::as_deref).unwrap_or("").to_string(),
            });
        }
        for k in text_rows(s, &format!("SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid={oid} AND contype IN ('p','u','c','f','x') ORDER BY conname"))? {
            table.constraints.insert(required(&k, 0)?.to_string(), ConstraintModel { contype: required(&k, 1)?.to_string(), def_sql: required(&k, 2)?.to_string() });
        }
        let ix_q = format!(
            "SELECT n.nspname, ic.relname, pg_get_indexdef(i.indexrelid) FROM pg_index i \
             JOIN pg_class ic ON ic.oid=i.indexrelid JOIN pg_namespace n ON n.oid=ic.relnamespace \
             LEFT JOIN pg_constraint c ON c.conindid=i.indexrelid AND c.contype IN ('p','u','x') \
             WHERE i.indrelid={oid} AND c.oid IS NULL ORDER BY 1, 2"
        );
        for ix in text_rows(s, &ix_q)? {
            let iname = required(&ix, 1)?.to_string();
            table.indexes.insert(iname.clone(), IndexModel { schema: required(&ix, 0)?.to_string(), name: iname, def_sql: required(&ix, 2)?.to_string() });
        }
        model.tables.insert((sc, nm), table);
    }

    for r in text_rows(s, &format!("SELECT c.oid, n.nspname, c.relname, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE {ns_filter} AND c.relkind IN ('v','m') ORDER BY 2, 3"))? {
        let oid = required(&r, 0)?;
        let def_rows = text_rows(s, &format!("SELECT pg_catalog.pg_get_viewdef({oid}::pg_catalog.oid)"))?;
        let def_sql = def_rows.first().and_then(|d| d.first()).and_then(Option::as_deref).unwrap_or("").trim_end_matches(';').to_string();
        model.views.insert((required(&r, 1)?.to_string(), required(&r, 2)?.to_string()), ViewModel { is_mat: required(&r, 3)? == "m", def_sql });
    }

    let fn_q = format!(
        "SELECT p.oid, n.nspname, p.proname, p.prokind, pg_get_function_identity_arguments(p.oid) \
         FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE {ns_filter} AND p.prokind IN ('f','p') ORDER BY 2, 3, 5"
    );
    for r in text_rows(s, &fn_q)? {
        let (oid, sc, nm, id_args) = (required(&r, 0)?, required(&r, 1)?, required(&r, 2)?, required(&r, 4)?);
        let key = format!("{sc}.{nm}({id_args})");
        let drop_sig = format!("{}({id_args})", format_qname(sc, nm)?);
        let raw = text_rows(s, &format!("SELECT pg_get_functiondef({oid}::oid)"))?
            .first().and_then(|d| d.first()).and_then(Option::as_deref).unwrap_or("").trim_end().to_string();
        let def_sql = if raw.ends_with(';') { raw } else { format!("{raw};") };
        model.functions.insert(key, FunctionModel { is_proc: required(&r, 3)? == "p", drop_sig, def_sql });
    }
    Ok(model)
}

// ----------------------------------------------------------------------------- diff & hazard classification

struct SchemaPlan {
    changes: Vec<SchemaChangeItem>,
    statements: Vec<String>,
    destructive_statements: Vec<String>,
    hazards: Vec<MigrationHazard>,
    destructive: bool,
}

fn format_qname(schema: &str, name: &str) -> CliResult<String> { Ok(format!("{}.{}", quote_ident(schema)?, quote_ident(name)?)) }
fn push_ch(out: &mut Vec<SchemaChangeItem>, kind: &'static str, object_type: &'static str, name: String, details: Vec<String>, destructive: bool) {
    out.push(SchemaChangeItem { kind, object_type, name, details, destructive });
}

fn format_col_def(name: &str, col: &ColumnModel) -> CliResult<String> {
    let mut def = format!("{} {}", quote_ident(name)?, col.type_sql);
    match col.identity.as_str() {
        "a" => def.push_str(" GENERATED ALWAYS AS IDENTITY"),
        "d" => def.push_str(" GENERATED BY DEFAULT AS IDENTITY"),
        _ => match (col.generated.as_str(), col.default_expr.as_deref()) {
            ("s", Some(e)) => def.push_str(&format!(" GENERATED ALWAYS AS ({e}) STORED")),
            ("v", Some(e)) => def.push_str(&format!(" GENERATED ALWAYS AS ({e}) VIRTUAL")),
            (_, Some(e)) => def.push_str(&format!(" DEFAULT {e}")),
            _ => {}
        },
    }
    if col.not_null && col.identity.is_empty() { def.push_str(" NOT NULL"); }
    Ok(def)
}

fn is_destructive_stmt(stmt: &str) -> bool {
    let u = stmt.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
    if ["DROP TABLE ", "DROP MATERIALIZED VIEW ", "DROP SEQUENCE ", "DROP TYPE ", "DROP DOMAIN ", "DROP SCHEMA ", "TRUNCATE "].iter().any(|p| u.starts_with(p))
        || (u.starts_with("ALTER TABLE ") && u.contains(" DROP COLUMN "))
    { return true; }
    analyze_migration_hazards(stmt).iter().any(|h| matches!(h.rule, "drop_table" | "drop_column" | "drop_schema_cascade" | "truncate"))
}

fn diff_models(cur: &SchemaModel, des: &SchemaModel) -> CliResult<SchemaPlan> {
    let (mut changes, mut stmts) = (Vec::new(), Vec::new());
    let (mut drop_views, mut add_views, mut drop_cons, mut drop_idxs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut drop_cols, mut add_cols, mut alter_cols, mut add_cons) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut post_fks, mut post_idxs, mut drop_tables, mut drop_seqs) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut drop_types, mut drop_schemas) = (Vec::new(), Vec::new());

    // 1. Schemas
    for sc in des.schemas.difference(&cur.schemas) {
        stmts.push(format!("CREATE SCHEMA {};", quote_ident(sc)?));
        push_ch(&mut changes, "added", "schema", sc.clone(), vec![], false);
    }
    for sc in cur.schemas.difference(&des.schemas).filter(|s| s.as_str() != "public") {
        drop_schemas.push(format!("DROP SCHEMA {};", quote_ident(sc)?));
        push_ch(&mut changes, "removed", "schema", sc.clone(), vec![], true);
    }

    // 2. Types & domains
    for (k, dt) in &des.types {
        let (qn, ot) = (format_qname(&k.0, &k.1)?, if dt.kind == "d" { "domain" } else { "type" });
        match cur.types.get(k) {
            None => { stmts.push(dt.create_sql.clone()); push_ch(&mut changes, "added", ot, format!("{}.{}", k.0, k.1), vec![], false); }
            Some(ct) if ct != dt => {
                drop_types.push(format!("DROP {} {qn};", if ct.kind == "d" { "DOMAIN" } else { "TYPE" }));
                stmts.push(dt.create_sql.clone());
                push_ch(&mut changes, "modified", ot, format!("{}.{}", k.0, k.1), vec!["definition changed".into()], true);
            }
            _ => {}
        }
    }
    for (k, ct) in &cur.types {
        if !des.types.contains_key(k) {
            let (kw, ot) = if ct.kind == "d" { ("DOMAIN", "domain") } else { ("TYPE", "type") };
            drop_types.push(format!("DROP {kw} {};", format_qname(&k.0, &k.1)?));
            push_ch(&mut changes, "removed", ot, format!("{}.{}", k.0, k.1), vec![], true);
        }
    }

    // 3. Sequences
    for (k, ds) in &des.sequences {
        let qn = format_qname(&k.0, &k.1)?;
        let cyc = if ds.cycle { " CYCLE" } else { "" };
        match cur.sequences.get(k) {
            None => {
                stmts.push(format!("CREATE SEQUENCE {qn} AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}{cyc};", ds.data_type, ds.start, ds.increment, ds.min, ds.max, ds.cache));
                push_ch(&mut changes, "added", "sequence", format!("{}.{}", k.0, k.1), vec![], false);
            }
            Some(cs) if cs != ds => {
                let c = if ds.cycle { "CYCLE" } else { "NO CYCLE" };
                stmts.push(format!("ALTER SEQUENCE {qn} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {} {c};", ds.start, ds.increment, ds.min, ds.max, ds.cache));
                push_ch(&mut changes, "modified", "sequence", format!("{}.{}", k.0, k.1), vec!["parameters changed".into()], false);
            }
            _ => {}
        }
    }
    for k in cur.sequences.keys().filter(|k| !des.sequences.contains_key(*k)) {
        drop_seqs.push(format!("DROP SEQUENCE {};", format_qname(&k.0, &k.1)?));
        push_ch(&mut changes, "removed", "sequence", format!("{}.{}", k.0, k.1), vec![], true);
    }

    // 4. New tables & diffs of existing tables
    for (k, dt) in &des.tables {
        let (qn, tname) = (format_qname(&k.0, &k.1)?, format!("{}.{}", k.0, k.1));
        let Some(ct) = cur.tables.get(k) else {
            let mut lines = Vec::new();
            for cname in &dt.column_order {
                if let Some(col) = dt.columns.get(cname) { lines.push(format!("    {}", format_col_def(cname, col)?)); }
            }
            for (cname, con) in &dt.constraints {
                if con.contype == "f" { post_fks.push(format!("ALTER TABLE {qn} ADD CONSTRAINT {} {};", quote_ident(cname)?, con.def_sql)); }
                else { lines.push(format!("    CONSTRAINT {} {}", quote_ident(cname)?, con.def_sql)); }
            }
            stmts.push(if lines.is_empty() { format!("CREATE TABLE {qn} ();") } else { format!("CREATE TABLE {qn} (\n{}\n);", lines.join(",\n")) });
            for ix in dt.indexes.values() { post_idxs.push(format!("{};", ix.def_sql.trim_end_matches(';'))); }
            push_ch(&mut changes, "added", "table", tname, vec![], false);
            continue;
        };
        for (cn, cc) in &ct.constraints {
            match dt.constraints.get(cn) {
                None => { drop_cons.push(format!("ALTER TABLE {qn} DROP CONSTRAINT {};", quote_ident(cn)?)); push_ch(&mut changes, "removed", "constraint", format!("{tname}.{cn}"), vec![], false); }
                Some(dc) if dc != cc => {
                    drop_cons.push(format!("ALTER TABLE {qn} DROP CONSTRAINT {};", quote_ident(cn)?));
                    let s = format!("ALTER TABLE {qn} ADD CONSTRAINT {} {};", quote_ident(cn)?, dc.def_sql);
                    if dc.contype == "f" { post_fks.push(s); } else { add_cons.push(s); }
                    push_ch(&mut changes, "modified", "constraint", format!("{tname}.{cn}"), vec![format!("{} -> {}", cc.def_sql, dc.def_sql)], false);
                }
                _ => {}
            }
        }
        for (cn, dc) in &dt.constraints {
            if !ct.constraints.contains_key(cn) {
                let s = format!("ALTER TABLE {qn} ADD CONSTRAINT {} {};", quote_ident(cn)?, dc.def_sql);
                if dc.contype == "f" { post_fks.push(s); } else { add_cons.push(s); }
                push_ch(&mut changes, "added", "constraint", format!("{tname}.{cn}"), vec![], false);
            }
        }
        for (iname, cix) in &ct.indexes {
            match dt.indexes.get(iname) {
                None => { drop_idxs.push(format!("DROP INDEX {};", format_qname(&cix.schema, &cix.name)?)); push_ch(&mut changes, "removed", "index", format!("{}.{}", cix.schema, cix.name), vec![], false); }
                Some(dix) if dix.def_sql != cix.def_sql => {
                    drop_idxs.push(format!("DROP INDEX {};", format_qname(&cix.schema, &cix.name)?));
                    post_idxs.push(format!("{};", dix.def_sql.trim_end_matches(';')));
                    push_ch(&mut changes, "modified", "index", format!("{}.{}", dix.schema, dix.name), vec!["definition changed".into()], false);
                }
                _ => {}
            }
        }
        for (iname, dix) in &dt.indexes {
            if !ct.indexes.contains_key(iname) { post_idxs.push(format!("{};", dix.def_sql.trim_end_matches(';'))); push_ch(&mut changes, "added", "index", format!("{}.{}", dix.schema, dix.name), vec![], false); }
        }
        for cname in ct.columns.keys().filter(|c| !dt.columns.contains_key(*c)) {
            drop_cols.push(format!("ALTER TABLE {qn} DROP COLUMN {};", quote_ident(cname)?));
            push_ch(&mut changes, "removed", "column", format!("{tname}.{cname}"), vec![], true);
        }
        for cname in &dt.column_order {
            let Some(dc) = dt.columns.get(cname) else { continue };
            let qcol = quote_ident(cname)?;
            match ct.columns.get(cname) {
                None => { add_cols.push(format!("ALTER TABLE {qn} ADD COLUMN {};", format_col_def(cname, dc)?)); push_ch(&mut changes, "added", "column", format!("{tname}.{cname}"), vec![], false); }
                Some(cc) if cc != dc => {
                    let mut details = Vec::new();
                    if cc.type_sql != dc.type_sql { alter_cols.push(format!("ALTER TABLE {qn} ALTER COLUMN {qcol} TYPE {};", dc.type_sql)); details.push(format!("type {} -> {}", cc.type_sql, dc.type_sql)); }
                    if cc.default_expr != dc.default_expr {
                        alter_cols.push(match &dc.default_expr { Some(e) => format!("ALTER TABLE {qn} ALTER COLUMN {qcol} SET DEFAULT {e};"), None => format!("ALTER TABLE {qn} ALTER COLUMN {qcol} DROP DEFAULT;") });
                        details.push("default changed".into());
                    }
                    if cc.not_null != dc.not_null {
                        alter_cols.push(format!("ALTER TABLE {qn} ALTER COLUMN {qcol} {} NOT NULL;", if dc.not_null { "SET" } else { "DROP" }));
                        details.push(if dc.not_null { "NOT NULL added".into() } else { "NOT NULL removed".into() });
                    }
                    push_ch(&mut changes, "modified", "column", format!("{tname}.{cname}"), details, false);
                }
                _ => {}
            }
        }
    }
    for k in cur.tables.keys().filter(|k| !des.tables.contains_key(*k)) {
        drop_tables.push(format!("DROP TABLE {};", format_qname(&k.0, &k.1)?));
        push_ch(&mut changes, "removed", "table", format!("{}.{}", k.0, k.1), vec![], true);
    }

    // 5. Views & functions
    for (k, dv) in &des.views {
        let (qn, ot, kw) = (format_qname(&k.0, &k.1)?, if dv.is_mat { "materialized view" } else { "view" }, if dv.is_mat { "MATERIALIZED VIEW" } else { "VIEW" });
        match cur.views.get(k) {
            None => { add_views.push(format!("CREATE {kw} {qn} AS {};", dv.def_sql)); push_ch(&mut changes, "added", ot, format!("{}.{}", k.0, k.1), vec![], false); }
            Some(cv) if cv != dv => {
                if dv.is_mat || cv.is_mat {
                    drop_views.push(format!("DROP {} {qn};", if cv.is_mat { "MATERIALIZED VIEW" } else { "VIEW" }));
                    add_views.push(format!("CREATE {kw} {qn} AS {};", dv.def_sql));
                } else {
                    add_views.push(format!("CREATE OR REPLACE VIEW {qn} AS {};", dv.def_sql));
                }
                push_ch(&mut changes, "modified", ot, format!("{}.{}", k.0, k.1), vec!["query changed".into()], false);
            }
            _ => {}
        }
    }
    for (k, cv) in &cur.views {
        if !des.views.contains_key(k) {
            let (kw, ot) = if cv.is_mat { ("MATERIALIZED VIEW", "materialized view") } else { ("VIEW", "view") };
            drop_views.push(format!("DROP {kw} {};", format_qname(&k.0, &k.1)?));
            push_ch(&mut changes, "removed", ot, format!("{}.{}", k.0, k.1), vec![], false);
        }
    }
    for (sig, df) in &des.functions {
        let ot = if df.is_proc { "procedure" } else { "function" };
        match cur.functions.get(sig) {
            None => { add_views.push(df.def_sql.clone()); push_ch(&mut changes, "added", ot, sig.clone(), vec![], false); }
            Some(cf) if cf != df => { add_views.push(df.def_sql.clone()); push_ch(&mut changes, "modified", ot, sig.clone(), vec!["definition changed".into()], false); }
            _ => {}
        }
    }
    for (sig, cf) in &cur.functions {
        if !des.functions.contains_key(sig) {
            let (kw, ot) = if cf.is_proc { ("PROCEDURE", "procedure") } else { ("FUNCTION", "function") };
            drop_views.push(format!("DROP {kw} {};", cf.drop_sig));
            push_ch(&mut changes, "removed", ot, sig.clone(), vec![], false);
        }
    }

    for part in [drop_views, drop_cons, drop_idxs, drop_cols, add_cols, alter_cols, add_cons, post_fks, post_idxs, add_views, drop_tables, drop_seqs, drop_types, drop_schemas] {
        stmts.extend(part);
    }

    let mut hazards = analyze_migration_hazards(&stmts.join("\n"));
    let mut destructive_statements = Vec::new();
    for stmt in &stmts {
        if is_destructive_stmt(stmt) {
            destructive_statements.push(stmt.clone());
            let u = stmt.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
            if u.starts_with("DROP TYPE ") || u.starts_with("DROP DOMAIN ") {
                hazards.push(MigrationHazard { severity: "high", rule: "drop_type", line: 0, message: "DROP TYPE/DOMAIN removes a type definition destructively".into(), statement: stmt.clone() });
            } else if u.starts_with("DROP SCHEMA ") && !u.contains("CASCADE") {
                hazards.push(MigrationHazard { severity: "high", rule: "drop_schema", line: 0, message: "DROP SCHEMA removes a schema destructively".into(), statement: stmt.clone() });
            }
        }
    }
    let destructive = !destructive_statements.is_empty();
    Ok(SchemaPlan { changes, statements: stmts, destructive_statements, hazards, destructive })
}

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
