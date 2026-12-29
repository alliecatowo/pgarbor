//! `pgarbor branch merge <src> --into <dst> [--dry-run] [--ours|--theirs]`:
//! three-way schema, row, and sequence merge between two branches using their common ancestor.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Args;
use serde::Serialize;

use pgarbor::{
    BranchRef, ChangeKind, Database, Datum, DiffBase, PgError, SchemaChange,
    Session, SessionOptions, SqlState, StatementResult,
};
use pgarbor_branches::{
    find_merge_base, CreateOptions, CreateSource, DeleteOptions, MergeBaseSource,
    MergeResolution,
};
use pgarbor_common::BranchId;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths};

/// Arguments for `pgarbor branch merge`.
#[derive(Args, Debug)]
pub struct BranchMergeArgs {
    /// Source branch whose changes are merged into `--into`.
    pub src: String,
    /// Target branch to merge into.
    #[arg(long, value_name = "BRANCH")]
    pub into: String,
    /// Plan changes and detect conflicts without mutating the target branch.
    #[arg(long)]
    pub dry_run: bool,
    /// Resolve conflicts by keeping the target (`--into`) branch's version.
    #[arg(long, conflicts_with = "theirs")]
    pub ours: bool,
    /// Resolve conflicts by taking the source branch's version.
    #[arg(long, conflicts_with = "ours")]
    pub theirs: bool,
    #[command(flatten)]
    pub db: DbFlag,
}

impl BranchMergeArgs {
    fn resolution(&self) -> MergeResolution {
        if self.ours { MergeResolution::Ours } else if self.theirs { MergeResolution::Theirs } else { MergeResolution::Fail }
    }
}

/// One schema, row, or sequence conflict detected during a three-way merge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergeConflict {
    pub kind: String,
    pub object: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub conflict_type: String,
    pub detail: String,
    pub resolution: String,
}

/// Structured result of a three-way branch merge.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MergeReport {
    pub src: String,
    pub dst: String,
    pub base_seq: u64,
    pub base_branch: Option<String>,
    pub fast_forward: bool,
    pub already_up_to_date: bool,
    pub resolution: String,
    pub dry_run: bool,
    pub applied: bool,
    pub ddl_statements: Vec<String>,
    pub row_inserted: u64,
    pub row_updated: u64,
    pub row_deleted: u64,
    pub sequences_updated: u64,
    pub conflicts: Vec<MergeConflict>,
    pub resolved_conflicts: Vec<MergeConflict>,
    pub planned_sql: Vec<String>,
}

struct TempBranches<'a> { db: &'a Database, ids: Vec<BranchId> }
impl TempBranches<'_> {
    fn create(&mut self, source: CreateSource) -> Result<(BranchRef, String), PgError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let name = format!("pgarbor_merge_{ns}_{}", COUNTER.fetch_add(1, Ordering::Relaxed));
        let rec = self.db.engine().create_branch(&name, &source, &CreateOptions::default())?;
        self.ids.push(rec.id);
        Ok((BranchRef::Id(rec.id), name))
    }
}
impl Drop for TempBranches<'_> {
    fn drop(&mut self) {
        for id in &self.ids {
            let _ = self.db.engine().delete_branch(&BranchRef::Id(*id), &DeleteOptions::default(), &Default::default());
        }
    }
}

type Row = Vec<Option<String>>;
type RowMap = BTreeMap<Vec<Option<String>>, Row>;

#[derive(Clone, Debug)]
struct TableInfo { oid: String, sql: String }

#[derive(Clone, Debug)]
struct TableShape { columns: Vec<String>, quoted: Vec<String>, writable: Vec<bool>, key_indices: Vec<usize>, identity_always: Vec<bool> }

#[derive(Default)]
struct PlannedDdl {
    pre: Vec<String>,
    post: Vec<String>,
    new_tables: BTreeSet<String>,
    dropped_tables: BTreeSet<String>,
    added_columns: BTreeMap<String, Vec<String>>,
    dropped_columns: BTreeMap<String, Vec<String>>,
    blocked_tables: BTreeSet<String>,
}

/// CLI entrypoint for `pgarbor branch merge`.
pub fn run(ctx: &mut Ctx, args: &BranchMergeArgs) -> CliResult<Exit> {
    let path = paths::resolve_db(None, args.db.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::existing())?;
    let result = merge_on(&db, &args.src, &args.into, args.dry_run, args.resolution());
    let close_res = db.close().map_err(CliError::from);
    let report = result.map_err(CliError::from)?;
    close_res?;
    render_report(ctx, &report)
}

/// Execute or dry-run a 3-way merge of `src` into `dst` on an open [`Database`].
pub fn merge_on(db: &Database, src: &str, dst: &str, dry_run: bool, resolution: MergeResolution) -> Result<MergeReport, PgError> {
    let branches = db.engine().branches();
    let r_src = branches.get(&BranchRef::name(src))?;
    let r_dst = branches.get(&BranchRef::name(dst))?;
    let base = find_merge_base(&branches.snapshot().directory(), &r_src, &r_dst)?;
    pgarbor_branches::merge::reject_extra_databases(&r_src, &r_dst, &base)?;
    let mut report = MergeReport {
        src: src.to_string(),
        dst: dst.to_string(),
        base_seq: base.seq.0,
        base_branch: base.ancestor_branch_name.clone(),
        fast_forward: base.fast_forward,
        already_up_to_date: base.already_up_to_date,
        resolution: resolution.as_str().to_string(),
        dry_run,
        ..MergeReport::default()
    };
    if base.already_up_to_date || r_src.data_root == r_dst.data_root {
        report.already_up_to_date = true;
        return Ok(report);
    }

    let mut temps = TempBranches { db, ids: Vec::new() };
    let base_src = match base.source {
        MergeBaseSource::ForkPointOf(id) => CreateSource::ForkPoint(BranchRef::Id(id)),
        MergeBaseSource::BranchHead(id) => CreateSource::Branch(BranchRef::Id(id)),
    };
    let (base_ref, _) = temps.create(base_src)?;
    let (src_ref, src_name) = temps.create(CreateSource::Branch(BranchRef::Id(r_src.id)))?;
    let (dst_ref, dst_name) = temps.create(CreateSource::Branch(BranchRef::Id(r_dst.id)))?;

    let src_schema = db.diff_branch(&src_name, &DiffBase::Branch(base_ref.clone()))?.schema;
    let dst_schema = db.diff_branch(&dst_name, &DiffBase::Branch(base_ref.clone()))?.schema;
    let (mut base_s, mut src_s, mut dst_s) = (open_canonical(db, &base_ref)?, open_canonical(db, &src_ref)?, open_canonical(db, &dst_ref)?);

    let mut ddl = plan_schema_merge(&mut src_s, &mut dst_s, &src_schema, &dst_schema, resolution, &mut report)?;
    let (mut dml_sql, mut seq_sql) = (Vec::new(), Vec::new());
    plan_row_merge(&mut base_s, &mut src_s, &mut dst_s, &ddl, resolution, &mut report, &mut dml_sql)?;
    let seq_ctx = SequenceMergeInput {
        src_schema: &src_schema,
        dst_schema: &dst_schema,
        resolution,
    };
    plan_sequence_merge(&mut base_s, &mut src_s, &mut dst_s, &seq_ctx, &mut report, &mut seq_sql)?;
    drop((base_s, src_s, dst_s, temps));

    let mut all_sql = Vec::with_capacity(ddl.pre.len() + dml_sql.len() + seq_sql.len() + ddl.post.len());
    all_sql.append(&mut ddl.pre);
    all_sql.append(&mut dml_sql);
    all_sql.append(&mut seq_sql);
    all_sql.append(&mut ddl.post);
    report.planned_sql = all_sql.clone();

    if !report.conflicts.is_empty() {
        return Ok(report);
    }
    if dry_run || all_sql.is_empty() {
        report.applied = !dry_run;
        return Ok(report);
    }
    if db.engine().branches().get(&BranchRef::Id(r_dst.id))?.head_seq != r_dst.head_seq {
        return Err(PgError::new(SqlState::SERIALIZATION_FAILURE, format!("target branch \"{dst}\" changed during merge")));
    }

    let mut target = open_canonical(db, &BranchRef::Id(r_dst.id))?;
    target.simple_query("BEGIN")?;
    for stmt in &all_sql {
        if let Err(err) = target.simple_query(stmt) {
            let _ = target.simple_query("ROLLBACK");
            return Err(err);
        }
    }
    target.simple_query("COMMIT")?;
    report.applied = true;
    Ok(report)
}

fn record_conflict(report: &mut MergeReport, res: MergeResolution, kind: &str, obj: String, key: Option<String>, ctype: &str, detail: String) {
    let mut c = MergeConflict { kind: kind.into(), object: obj, key, conflict_type: ctype.into(), detail, resolution: "unresolved".into() };
    match res {
        MergeResolution::Fail => report.conflicts.push(c),
        MergeResolution::Ours => { c.resolution = "ours".into(); report.resolved_conflicts.push(c); }
        MergeResolution::Theirs => { c.resolution = "theirs".into(); report.resolved_conflicts.push(c); }
    }
}

fn open_canonical(db: &Database, branch: &BranchRef) -> Result<Session, PgError> {
    let g = |k: &str, v: &str| (k.to_string(), v.to_string());
    let startup_gucs = vec![
        g("search_path", ""), g("datestyle", "ISO, YMD"), g("intervalstyle", "postgres"),
        g("timezone", "UTC"), g("extra_float_digits", "1"), g("bytea_output", "hex"),
    ];
    db.session_on(branch, SessionOptions { startup_gucs, ..SessionOptions::default() })
}

fn query_text(session: &mut Session, sql: &str) -> Result<Vec<Row>, PgError> {
    let Some(StatementResult::Rows { rows, .. }) = session.simple_query(sql)?.pop().map(|o| o.result) else {
        return Err(PgError::internal(format!("query returned no rows result: {sql}")));
    };
    rows.into_iter().map(|row| row.into_iter().map(|d| match d {
        Datum::Null => Ok(None),
        Datum::Text(t) => Ok(Some(t)),
        _ => Err(PgError::internal("expected text column in merge query")),
    }).collect()).collect()
}

fn query_scalar(s: &mut Session, sql: &str) -> Result<Option<String>, PgError> {
    Ok(query_text(s, sql)?.pop().and_then(|mut r| r.pop()).flatten())
}

fn sql_lit(v: &Option<String>) -> String {
    match v {
        None => "NULL".to_string(),
        Some(s) if s.contains('\\') => format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

fn qident(name: &str) -> String { format!("\"{}\"", name.replace('"', "\"\"")) }
fn norm_sql(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches(';').to_string() }
fn split_q(name: &str) -> (&str, &str) { name.split_once('.').unwrap_or(("public", name)) }
fn q2(name: &str) -> String { let (s, o) = split_q(name); format!("{}.{}", qident(s), qident(o)) }
fn split_col(name: &str) -> Option<(&str, &str, &str)> {
    let mut p = name.splitn(3, '.');
    Some((p.next()?, p.next()?, p.next()?))
}

fn list_relations(session: &mut Session, kinds: &str) -> Result<BTreeMap<String, TableInfo>, PgError> {
    let sql = format!(
        "SELECT c.oid::text, n.nspname::text, c.relname::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN ({kinds}) AND c.relpersistence <> 't' \
           AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') ORDER BY 2, 3"
    );
    let mut map = BTreeMap::new();
    for row in query_text(session, &sql)? {
        if let [Some(oid), Some(schema), Some(rel)] = row.as_slice() {
            let name = format!("{schema}.{rel}");
            let sql_name = format!("{}.{}", qident(schema), qident(rel));
            map.insert(name.clone(), TableInfo { oid: oid.clone(), sql: sql_name });
        }
    }
    Ok(map)
}

fn table_shape(session: &mut Session, tbl: &TableInfo) -> Result<TableShape, PgError> {
    let attrs = query_text(session, &format!(
        "SELECT attname::text, attnum::text, attidentity::text, attgenerated::text FROM pg_catalog.pg_attribute \
         WHERE attrelid = {} AND attnum > 0 AND NOT attisdropped ORDER BY attnum", tbl.oid
    ))?;
    let pk = query_text(session, &format!(
        "SELECT indnkeyatts::text, indkey::text FROM pg_catalog.pg_index WHERE indrelid = {} AND indisprimary", tbl.oid
    ))?;
    let pk_nums: Vec<String> = match pk.first().map(Vec::as_slice) {
        Some([Some(cnt), Some(nums)]) => nums.split_whitespace().take(cnt.parse().unwrap_or(0)).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let mut s = TableShape { columns: vec![], quoted: vec![], writable: vec![], key_indices: vec![], identity_always: vec![] };
    for row in attrs {
        if let [Some(name), Some(num), id, generated] = row.as_slice() {
            if pk_nums.contains(num) { s.key_indices.push(s.columns.len()); }
            s.quoted.push(qident(name));
            s.columns.push(name.clone());
            s.identity_always.push(id.as_deref() == Some("a"));
            s.writable.push(generated.as_deref() == Some(""));
        }
    }
    Ok(s)
}

fn read_rows(session: &mut Session, tbl: &TableInfo, cols: &[String]) -> Result<Vec<Row>, PgError> {
    let proj: Vec<String> = cols.iter().map(|c| format!("{}::text", qident(c))).collect();
    query_text(session, &format!("SELECT {} FROM ONLY {}", proj.join(", "), tbl.sql))
}

fn index_by_pk(rows: Vec<Row>, pk_pos: &[usize]) -> RowMap {
    rows.into_iter().map(|row| {
        let key: Vec<Option<String>> = pk_pos.iter().map(|&i| row.get(i).cloned().flatten()).collect();
        (key, row)
    }).collect()
}

fn synthesize_create_table(session: &mut Session, name: &str) -> Result<Option<String>, PgError> {
    let Some(tbl) = list_relations(session, "'r'")?.remove(name) else { return Ok(None) };
    let attrs = query_text(session, &format!(
        "SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull::text, \
                pg_catalog.pg_get_expr(d.adbin, d.adrelid) FROM pg_catalog.pg_attribute a \
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE a.attrelid = {} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum", tbl.oid
    ))?;
    let mut defs = Vec::new();
    for row in attrs {
        if let [Some(col), Some(ty), Some(nn), def] = row.as_slice() {
            let mut d = format!("{} {ty}", qident(col));
            if let Some(expr) = def { d.push_str(&format!(" DEFAULT {expr}")); }
            if nn.starts_with('t') { d.push_str(" NOT NULL"); }
            defs.push(d);
        }
    }
    let cons = query_text(session, &format!(
        "SELECT conname::text, pg_catalog.pg_get_constraintdef(oid) FROM pg_catalog.pg_constraint \
         WHERE conrelid = {} ORDER BY contype DESC, conname", tbl.oid
    ))?;
    for row in cons {
        if let [Some(cn), Some(cd)] = row.as_slice() { defs.push(format!("CONSTRAINT {} {cd}", qident(cn))); }
    }
    Ok(Some(format!("CREATE TABLE {} ({})", tbl.sql, defs.join(", "))))
}

fn synthesize_add_column(session: &mut Session, full_name: &str) -> Result<Option<String>, PgError> {
    let Some((s, t, col)) = split_col(full_name) else { return Ok(None) };
    let Some(tbl) = list_relations(session, "'r'")?.remove(&format!("{s}.{t}")) else { return Ok(None) };
    let sql = format!(
        "SELECT pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull::text, \
                pg_catalog.pg_get_expr(d.adbin, d.adrelid) FROM pg_catalog.pg_attribute a \
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE a.attrelid = {} AND a.attname = {} AND NOT a.attisdropped",
        tbl.oid, sql_lit(&Some(col.to_string()))
    );
    let Some(row) = query_text(session, &sql)?.pop() else { return Ok(None) };
    let [Some(ty), Some(nn), def] = row.as_slice() else { return Ok(None) };
    let mut stmt = format!("ALTER TABLE {} ADD COLUMN {} {ty}", tbl.sql, qident(col));
    if let Some(expr) = def { stmt.push_str(&format!(" DEFAULT {expr}")); }
    if nn.starts_with('t') { stmt.push_str(" NOT NULL"); }
    Ok(Some(stmt))
}

fn synth_create(s: &mut Session, sc: &SchemaChange) -> Result<Option<String>, PgError> {
    match sc.object_type {
        "schema" => Ok(Some(format!("CREATE SCHEMA {}", qident(&sc.name)))),
        "table" => synthesize_create_table(s, &sc.name),
        "column" => synthesize_add_column(s, &sc.name),
        "index" => query_scalar(s, &format!("SELECT pg_catalog.pg_get_indexdef({})", sc.address.oid)),
        "view" => Ok(query_scalar(s, &format!("SELECT pg_catalog.pg_get_viewdef({})", sc.address.oid))?
            .map(|d| format!("CREATE OR REPLACE VIEW {} AS {d}", q2(&sc.name)))),
        "function" | "procedure" => query_scalar(s, &format!("SELECT pg_catalog.pg_get_functiondef({})", sc.address.oid)),
        "sequence" => Ok(Some(format!("CREATE SEQUENCE {}", q2(&sc.name)))),
        "constraint" => {
            let Some((sh, t, cn)) = split_col(&sc.name) else { return Ok(None) };
            Ok(query_scalar(s, &format!("SELECT pg_catalog.pg_get_constraintdef({})", sc.address.oid))?
                .map(|d| format!("ALTER TABLE {}.{} ADD CONSTRAINT {} {d}", qident(sh), qident(t), qident(cn))))
        }
        _ => Ok(None),
    }
}

fn synth_drop(sc: &SchemaChange) -> Option<String> {
    match sc.object_type {
        "schema" => Some(format!("DROP SCHEMA {}", qident(&sc.name))),
        "table" => Some(format!("DROP TABLE {}", q2(&sc.name))),
        "view" => Some(format!("DROP VIEW {}", q2(&sc.name))),
        "index" => Some(format!("DROP INDEX {}", q2(&sc.name))),
        "sequence" => Some(format!("DROP SEQUENCE {}", q2(&sc.name))),
        "column" => { let (s, t, c) = split_col(&sc.name)?; Some(format!("ALTER TABLE {}.{} DROP COLUMN {}", qident(s), qident(t), qident(c))) }
        "constraint" => { let (s, t, c) = split_col(&sc.name)?; Some(format!("ALTER TABLE {}.{} DROP CONSTRAINT {}", qident(s), qident(t), qident(c))) }
        "function" => Some(format!("DROP FUNCTION {}", sc.name)),
        "procedure" => Some(format!("DROP PROCEDURE {}", sc.name)),
        _ => None,
    }
}

fn plan_schema_merge(
    src_s: &mut Session,
    dst_s: &mut Session,
    src_schema: &[SchemaChange],
    dst_schema: &[SchemaChange],
    res: MergeResolution,
    report: &mut MergeReport,
) -> Result<PlannedDdl, PgError> {
    let mut ddl = PlannedDdl::default();
    let dst_map: BTreeMap<(&str, &str), &SchemaChange> = dst_schema.iter().map(|c| ((c.object_type, c.name.as_str()), c)).collect();
    let new_tbls: BTreeSet<&str> = src_schema.iter().filter(|c| c.object_type == "table" && c.kind == ChangeKind::Added).map(|c| c.name.as_str()).collect();
    let replaceable = |t: &str| matches!(t, "view" | "function" | "procedure");

    for sc in src_schema {
        if matches!(sc.object_type, "column" | "constraint") && sc.kind == ChangeKind::Added
            && let Some((s, t, _)) = split_col(&sc.name)
                && new_tbls.contains(format!("{s}.{t}").as_str()) { continue; }
        let label = format!("{} {}", sc.object_type, sc.name);
        let dc = dst_map.get(&(sc.object_type, sc.name.as_str())).copied();
        let emit = |list: &mut Vec<String>, rep: &mut MergeReport, stmt: String| {
            rep.ddl_statements.push(stmt.clone());
            list.push(stmt);
        };
        match (sc.kind, dc.map(|d| d.kind)) {
            (ChangeKind::Added, None) => match synth_create(src_s, sc)? {
                Some(stmt) => { record_meta(&mut ddl, sc, true); emit(&mut ddl.pre, report, stmt); }
                None => { mark_blocked(&mut ddl, sc); record_conflict(report, res, "schema", label.clone(), None, "unsupported_ddl", format!("unsupported DDL for adding {label}")); }
            },
            (ChangeKind::Added, Some(ChangeKind::Added)) => {
                let (s_sql, d_sql) = (synth_create(src_s, sc)?, dc.map(|d| synth_create(dst_s, d)).transpose()?.flatten());
                if s_sql.as_deref().zip(d_sql.as_deref()).is_some_and(|(a, b)| norm_sql(a) == norm_sql(b)) { continue; }
                mark_blocked(&mut ddl, sc);
                record_conflict(report, res, "schema", label.clone(), None, "insert_insert", format!("both branches added {label} differently"));
                if res == MergeResolution::Theirs {
                    if replaceable(sc.object_type) {
                        if let Some(st) = s_sql { emit(&mut ddl.pre, report, st); }
                    } else if let (Some(dr), Some(cr)) = (dc.and_then(synth_drop), s_sql) {
                        emit(&mut ddl.pre, report, dr);
                        emit(&mut ddl.pre, report, cr);
                    }
                }
            }
            (ChangeKind::Removed, None) => match synth_drop(sc) {
                Some(stmt) => { record_meta(&mut ddl, sc, false); emit(&mut ddl.post, report, stmt); }
                None => { mark_blocked(&mut ddl, sc); record_conflict(report, res, "schema", label.clone(), None, "unsupported_ddl", format!("unsupported DDL for dropping {label}")); }
            },
            (ChangeKind::Removed, Some(ChangeKind::Removed)) => record_meta(&mut ddl, sc, false),
            (ChangeKind::Removed, Some(_)) => {
                mark_blocked(&mut ddl, sc);
                record_conflict(report, res, "schema", label.clone(), None, "delete_modify", format!("source dropped {label} while target modified it"));
                if res == MergeResolution::Theirs && let Some(stmt) = synth_drop(sc) { record_meta(&mut ddl, sc, false); emit(&mut ddl.post, report, stmt); }
            }
            (ChangeKind::Modified, None) if sc.object_type == "table" => {}
            (ChangeKind::Modified, None) if replaceable(sc.object_type) => {
                if let Some(st) = synth_create(src_s, sc)? { emit(&mut ddl.pre, report, st); }
            }
            (ChangeKind::Modified, None) => {
                mark_blocked(&mut ddl, sc);
                record_conflict(report, res, "schema", label.clone(), None, "unsupported_ddl", format!("unsupported DDL for modifying {label}"));
            }
            (ChangeKind::Modified, Some(ChangeKind::Modified)) if sc.object_type == "table" => {}
            (ChangeKind::Modified, Some(ChangeKind::Modified)) if replaceable(sc.object_type) => {
                let (s_sql, d_sql) = (synth_create(src_s, sc)?, dc.map(|d| synth_create(dst_s, d)).transpose()?.flatten());
                if s_sql.as_deref().zip(d_sql.as_deref()).is_some_and(|(a, b)| norm_sql(a) == norm_sql(b)) { continue; }
                record_conflict(report, res, "schema", label.clone(), None, "modify_modify", format!("both branches modified {label} differently"));
                if res == MergeResolution::Theirs && let Some(st) = s_sql { emit(&mut ddl.pre, report, st); }
            }
            (ChangeKind::Modified, Some(other)) => {
                let ctype = if other == ChangeKind::Removed { "modify_delete" } else { "modify_modify" };
                mark_blocked(&mut ddl, sc);
                record_conflict(report, res, "schema", label.clone(), None, ctype, format!("conflicting schema changes on {label}"));
                if res == MergeResolution::Theirs && replaceable(sc.object_type)
                    && let Some(st) = synth_create(src_s, sc)? { emit(&mut ddl.pre, report, st); }
            }
            (_, Some(_)) => {
                mark_blocked(&mut ddl, sc);
                record_conflict(report, res, "schema", label.clone(), None, "incompatible_schema", format!("incompatible schema changes on {label}"));
            }
        }
    }
    Ok(ddl)
}

fn record_meta(ddl: &mut PlannedDdl, sc: &SchemaChange, added: bool) {
    match sc.object_type {
        "table" => { (if added { &mut ddl.new_tables } else { &mut ddl.dropped_tables }).insert(sc.name.clone()); }
        "column" => if let Some((s, t, c)) = split_col(&sc.name) {
            (if added { &mut ddl.added_columns } else { &mut ddl.dropped_columns }).entry(format!("{s}.{t}")).or_default().push(c.to_string());
        },
        _ => {}
    }
}

fn mark_blocked(ddl: &mut PlannedDdl, sc: &SchemaChange) {
    if sc.object_type == "table" { ddl.blocked_tables.insert(sc.name.clone()); }
    else if sc.object_type == "column"
        && let Some((s, t, _)) = split_col(&sc.name) { ddl.blocked_tables.insert(format!("{s}.{t}")); }
}

fn plan_row_merge(
    base_s: &mut Session, src_s: &mut Session, dst_s: &mut Session,
    ddl: &PlannedDdl, res: MergeResolution, report: &mut MergeReport, dml: &mut Vec<String>,
) -> Result<(), PgError> {
    let (base_t, src_t, dst_t) = (list_relations(base_s, "'r'")?, list_relations(src_s, "'r'")?, list_relations(dst_s, "'r'")?);
    for name in &ddl.new_tables {
        let Some(tbl) = src_t.get(name) else { continue };
        let shape = table_shape(src_s, tbl)?;
        for row in read_rows(src_s, tbl, &shape.columns)? {
            dml.push(build_insert(&tbl.sql, &shape, &row));
            report.row_inserted += 1;
        }
    }
    for (name, b_tbl) in &base_t {
        if ddl.dropped_tables.contains(name) || ddl.blocked_tables.contains(name) { continue; }
        let (Some(s_tbl), Some(d_tbl)) = (src_t.get(name), dst_t.get(name)) else { continue };
        let (b_sh, s_sh, d_sh) = (table_shape(base_s, b_tbl)?, table_shape(src_s, s_tbl)?, table_shape(dst_s, d_tbl)?);
        if b_sh.key_indices.is_empty() {
            if read_rows(base_s, b_tbl, &b_sh.columns)? != read_rows(src_s, s_tbl, &b_sh.columns)? {
                record_conflict(report, res, "row", format!("table {name}"), None, "no_primary_key", format!("table {name} has no primary key for 3-way row merge"));
            }
            continue;
        }
        let dropped = ddl.dropped_columns.get(name);
        let common: Vec<String> = b_sh.columns.iter().filter(|c| s_sh.columns.contains(c) && d_sh.columns.contains(c) && dropped.is_none_or(|d| !d.contains(c))).cloned().collect();
        let added: Vec<String> = ddl.added_columns.get(name).cloned().unwrap_or_default().into_iter().filter(|c| s_sh.columns.contains(c)).collect();
        let mut s_cols = common.clone();
        s_cols.extend(added.iter().cloned());
        let pk_pos: Vec<usize> = b_sh.key_indices.iter().filter_map(|&i| common.iter().position(|c| c == &b_sh.columns[i])).collect();
        if pk_pos.len() != b_sh.key_indices.len() { continue; }

        let b_map = index_by_pk(read_rows(base_s, b_tbl, &common)?, &pk_pos);
        let s_map = index_by_pk(read_rows(src_s, s_tbl, &s_cols)?, &pk_pos);
        let d_map = index_by_pk(read_rows(dst_s, d_tbl, &common)?, &pk_pos);
        let keys: BTreeSet<&Vec<Option<String>>> = b_map.keys().chain(s_map.keys()).chain(d_map.keys()).collect();
        let sh = TableShape {
            quoted: s_cols.iter().map(|c| qident(c)).collect(),
            writable: vec![true; s_cols.len()],
            key_indices: pk_pos,
            identity_always: s_cols.iter().map(|c| s_sh.columns.iter().position(|sc| sc == c).is_some_and(|i| s_sh.identity_always[i])).collect(),
            columns: s_cols,
        };
        let (mut dels, mut upds, mut ins) = (Vec::new(), Vec::new(), Vec::new());
        for key in keys {
            let (b, s_full, d) = (b_map.get(key), s_map.get(key), d_map.get(key));
            let s_com = s_full.map(|r| &r[..common.len()]);
            let (sc, dc) = (b.map(Vec::as_slice) != s_com, b != d);
            let extra = !added.is_empty() && s_full.is_some_and(|r| r[common.len()..].iter().any(Option::is_some));
            if !sc && !extra { continue; }
            if sc && dc && s_com != d.map(Vec::as_slice) {
                let ctype = match (b.is_some(), d.is_some(), s_full.is_some()) {
                    (false, true, true) => "insert_insert",
                    (true, true, true) => "modify_modify",
                    (true, false, true) => "delete_modify",
                    (true, true, false) => "modify_delete",
                    _ => "modify_modify",
                };
                let kdesc = format_pk(&sh, key);
                record_conflict(report, res, "row", name.clone(), Some(kdesc.clone()), ctype, format!("row {kdesc} of table {name} changed on both branches ({ctype})"));
                if res != MergeResolution::Theirs { continue; }
            } else if sc && dc {
                continue;
            }
            match (d, s_full) {
                (Some(_), None) => { dels.push(build_delete(&d_tbl.sql, &sh, key)); report.row_deleted += 1; }
                (None, Some(row)) => { ins.push(build_insert(&d_tbl.sql, &sh, row)); report.row_inserted += 1; }
                (Some(old), Some(new)) => if let Some(u) = build_update(&d_tbl.sql, &sh, key, old, new) { upds.push(u); report.row_updated += 1; },
                (None, None) => {}
            }
        }
        dml.extend(dels);
        dml.extend(upds);
        dml.extend(ins);
    }
    Ok(())
}

struct SequenceMergeInput<'a> {
    src_schema: &'a [SchemaChange],
    dst_schema: &'a [SchemaChange],
    resolution: MergeResolution,
}

fn plan_sequence_merge(
    base_s: &mut Session, src_s: &mut Session, dst_s: &mut Session,
    input: &SequenceMergeInput<'_>, report: &mut MergeReport, seq_sql: &mut Vec<String>,
) -> Result<(), PgError> {
    let (src_schema, dst_schema, res) = (input.src_schema, input.dst_schema, input.resolution);
    let (bs, ss, ds) = (list_relations(base_s, "'S'")?, list_relations(src_s, "'S'")?, list_relations(dst_s, "'S'")?);
    let read_seq = |s: &mut Session, t: &TableInfo| -> Result<Option<(String, String)>, PgError> {
        Ok(query_text(s, &format!("SELECT last_value::text, is_called::text FROM {}", t.sql))?.pop().and_then(|r| match r.as_slice() {
            [Some(v), Some(c)] => Some((v.clone(), c.clone())), _ => None,
        }))
    };
    for (name, bt) in &bs {
        let (Some(st), Some(dt)) = (ss.get(name), ds.get(name)) else { continue };
        if src_schema.iter().chain(dst_schema).any(|c| c.object_type == "sequence" && c.name == *name) { continue; }
        let (Some(bv), Some(sv), Some(dv)) = (read_seq(base_s, bt)?, read_seq(src_s, st)?, read_seq(dst_s, dt)?) else { continue };
        if bv == sv || sv == dv { continue; }
        if bv != dv {
            record_conflict(report, res, "sequence", name.clone(), None, "modify_modify", format!("sequence {name} changed on both branches (ours={}, theirs={})", dv.0, sv.0));
            if res != MergeResolution::Theirs { continue; }
        }
        let called = if sv.1.starts_with('t') { "true" } else { "false" };
        seq_sql.push(format!("SELECT pg_catalog.setval({}, {}, {called})", sql_lit(&Some(dt.sql.clone())), sv.0));
        report.sequences_updated += 1;
    }
    Ok(())
}

fn format_pk(sh: &TableShape, key: &[Option<String>]) -> String {
    let names: Vec<&str> = sh.key_indices.iter().map(|&i| sh.quoted[i].as_str()).collect();
    let vals: Vec<String> = key.iter().map(sql_lit).collect();
    format!("({}) = ({})", names.join(", "), vals.join(", "))
}
fn pk_where(sh: &TableShape, key: &[Option<String>]) -> String {
    sh.key_indices.iter().zip(key).map(|(&i, v)| format!("{} = {}", sh.quoted[i], sql_lit(v))).collect::<Vec<_>>().join(" AND ")
}
fn build_insert(tbl: &str, sh: &TableShape, row: &[Option<String>]) -> String {
    let ov = if sh.identity_always.contains(&true) { " OVERRIDING SYSTEM VALUE" } else { "" };
    format!("INSERT INTO {tbl} ({}){ov} VALUES ({})", sh.quoted.join(", "), row.iter().map(sql_lit).collect::<Vec<_>>().join(", "))
}
fn build_update(tbl: &str, sh: &TableShape, key: &[Option<String>], old: &[Option<String>], new: &[Option<String>]) -> Option<String> {
    let sets: Vec<String> = sh.quoted.iter().enumerate()
        .filter(|(i, _)| sh.writable[*i] && old.get(*i) != Some(&new[*i]))
        .map(|(i, c)| format!("{c} = {}", sql_lit(&new[i]))).collect();
    (!sets.is_empty()).then(|| format!("UPDATE ONLY {tbl} SET {} WHERE {}", sets.join(", "), pk_where(sh, key)))
}
fn build_delete(tbl: &str, sh: &TableShape, key: &[Option<String>]) -> String {
    format!("DELETE FROM ONLY {tbl} WHERE {}", pk_where(sh, key))
}

fn render_report(ctx: &mut Ctx, r: &MergeReport) -> CliResult<Exit> {
    let exit = if r.conflicts.is_empty() { Exit::OK } else { Exit::REFUSED };
    if ctx.json { ctx.emit_json(r)?; return Ok(exit); }
    if r.already_up_to_date {
        ctx.out_line(&format!("\"{}\" is already up to date with \"{}\"", r.dst, r.src));
        return Ok(Exit::OK);
    }
    if !r.conflicts.is_empty() {
        ctx.out_line(&format!("merge of \"{}\" into \"{}\" aborted with {} conflict(s) (base commit {}):", r.src, r.dst, r.conflicts.len(), r.base_seq));
        for c in &r.conflicts { ctx.out_line(&format!("  [{} / {}] {}", c.kind, c.conflict_type, c.detail)); }
        return Ok(exit);
    }
    let verb = if r.applied { "merged" } else { "would merge" };
    let mode = if r.fast_forward { " (fast-forward)" } else { "" };
    ctx.out_line(&format!("{verb} \"{}\" into \"{}\"{mode}: {} ddl, {} inserted, {} updated, {} deleted, {} sequences",
        r.src, r.dst, r.ddl_statements.len(), r.row_inserted, r.row_updated, r.row_deleted, r.sequences_updated));
    if !r.resolved_conflicts.is_empty() {
        ctx.out_line(&format!("resolved {} conflict(s) using --{}:", r.resolved_conflicts.len(), r.resolution));
        for c in &r.resolved_conflicts { ctx.out_line(&format!("  [{} / {}] {}", c.kind, c.conflict_type, c.detail)); }
    }
    if r.dry_run { for stmt in &r.planned_sql { ctx.out_line(&format!("  {stmt};")); } }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor::OpenOptions;

    fn make_db(name: &str) -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::create(dir.path().join(name), OpenOptions::default()).expect("create");
        (dir, db)
    }
    fn exec(db: &Database, branch: &str, sql: &str) {
        db.session(branch, SessionOptions::default()).expect("session").simple_query(sql).expect("query");
    }
    fn query_all(db: &Database, branch: &str, sql: &str) -> Vec<Vec<String>> {
        let mut s = db.session(branch, SessionOptions::default()).expect("session");
        let Some(StatementResult::Rows { rows, .. }) = s.simple_query(sql).expect("query").pop().map(|o| o.result) else { panic!("rows"); };
        rows.into_iter().map(|r| r.into_iter().map(|d| d.as_str().unwrap_or("NULL").to_string()).collect()).collect()
    }

    #[test]
    fn clean_three_way_row_and_ddl_merge() {
        let (_dir, db) = make_db("merge_clean.pga");
        exec(&db, "main", "CREATE TABLE items (id int PRIMARY KEY, v text); INSERT INTO items VALUES (1, 'a'), (2, 'b')");
        db.create_branch("feat", "main").unwrap();
        exec(&db, "main", "UPDATE items SET v = 'B' WHERE id = 2; INSERT INTO items VALUES (3, 'c')");
        exec(&db, "feat", "UPDATE items SET v = 'A' WHERE id = 1; INSERT INTO items VALUES (4, 'd'); \
             CREATE TABLE notes (id int PRIMARY KEY, body text); INSERT INTO notes VALUES (10, 'hi'); \
             ALTER TABLE items ADD COLUMN tag text");

        let dry = merge_on(&db, "feat", "main", true, MergeResolution::Fail).unwrap();
        assert!(!dry.applied && dry.conflicts.is_empty(), "{:?}", dry.conflicts);
        assert_eq!((dry.row_inserted, dry.row_updated), (2, 1));
        assert_eq!(query_all(&db, "main", "SELECT count(*)::text FROM items"), vec![vec!["3"]]);

        let merged = merge_on(&db, "feat", "main", false, MergeResolution::Fail).unwrap();
        assert!(merged.applied && merged.conflicts.is_empty(), "{:?}", merged.conflicts);
        assert_eq!(query_all(&db, "main", "SELECT id::text, v FROM items ORDER BY id"), vec![vec!["1", "A"], vec!["2", "B"], vec!["3", "c"], vec!["4", "d"]]);
        assert_eq!(query_all(&db, "main", "SELECT body FROM notes WHERE id = 10"), vec![vec!["hi"]]);
    }

    #[test]
    fn detects_row_conflicts_and_supports_ours_and_theirs() {
        let (_dir, db) = make_db("merge_conflict.pga");
        exec(&db, "main", "CREATE TABLE t (id int PRIMARY KEY, v text); INSERT INTO t VALUES (1, 'base'), (2, 'base')");
        db.create_branch("feat", "main").unwrap();
        exec(&db, "main", "UPDATE t SET v = 'ours' WHERE id = 1; DELETE FROM t WHERE id = 2; INSERT INTO t VALUES (3, 'ours')");
        exec(&db, "feat", "UPDATE t SET v = 'theirs' WHERE id = 1; UPDATE t SET v = 'theirs' WHERE id = 2; INSERT INTO t VALUES (3, 'theirs'); INSERT INTO t VALUES (4, 'only-src')");

        let fail = merge_on(&db, "feat", "main", false, MergeResolution::Fail).unwrap();
        assert!(!fail.applied);
        assert_eq!(fail.conflicts.len(), 3, "{:?}", fail.conflicts);
        assert_eq!(query_all(&db, "main", "SELECT id::text, v FROM t ORDER BY id"), vec![vec!["1", "ours"], vec!["3", "ours"]]);

        let dry_ours = merge_on(&db, "feat", "main", true, MergeResolution::Ours).unwrap();
        assert!(dry_ours.conflicts.is_empty() && dry_ours.resolved_conflicts.len() == 3 && dry_ours.row_inserted == 1);

        let theirs = merge_on(&db, "feat", "main", false, MergeResolution::Theirs).unwrap();
        assert!(theirs.applied && theirs.resolved_conflicts.len() == 3);
        assert_eq!(query_all(&db, "main", "SELECT id::text, v FROM t ORDER BY id"), vec![vec!["1", "theirs"], vec!["2", "theirs"], vec!["3", "theirs"], vec!["4", "only-src"]]);
    }

    #[test]
    fn sibling_branch_merge_and_schema_conflict_detection() {
        let (_dir, db) = make_db("merge_sibling.pga");
        exec(&db, "main", "CREATE TABLE items (id int PRIMARY KEY, v text); INSERT INTO items VALUES (1, 'base')");
        db.create_branch("a", "main").unwrap();
        exec(&db, "main", "INSERT INTO items VALUES (2, 'main-mid')");
        db.create_branch("b", "main").unwrap();
        exec(&db, "a", "INSERT INTO items VALUES (10, 'from-a')");
        exec(&db, "b", "INSERT INTO items VALUES (20, 'from-b')");

        let sib = merge_on(&db, "a", "b", false, MergeResolution::Fail).unwrap();
        assert!(sib.applied, "{:?}", sib.conflicts);
        assert_eq!(query_all(&db, "b", "SELECT id::text AS k FROM items ORDER BY id"), vec![vec!["1"], vec!["2"], vec!["10"], vec!["20"]]);

        exec(&db, "a", "CREATE TABLE s (id int PRIMARY KEY, x int)");
        exec(&db, "b", "CREATE TABLE s (id int PRIMARY KEY, y text)");
        let sc = merge_on(&db, "a", "b", false, MergeResolution::Fail).unwrap();
        assert!(!sc.applied);
        assert!(sc.conflicts.iter().any(|c| c.kind == "schema" && c.object == "table public.s"), "{:?}", sc.conflicts);
    }

    #[test]
    fn convergent_edits_and_json_report_exit_codes() {
        let (_dir, db) = make_db("merge_conv.pga");
        exec(&db, "main", "CREATE TABLE t (id int PRIMARY KEY, v text); INSERT INTO t VALUES (1, 'a')");
        db.create_branch("feat", "main").unwrap();
        exec(&db, "main", "UPDATE t SET v = 'same' WHERE id = 1; INSERT INTO t VALUES (2, 'both')");
        exec(&db, "feat", "UPDATE t SET v = 'same' WHERE id = 1; INSERT INTO t VALUES (2, 'both')");
        let r = merge_on(&db, "feat", "main", false, MergeResolution::Fail).unwrap();
        assert!(r.applied && r.conflicts.is_empty());

        #[derive(Clone, Default)]
        struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for SharedBuf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.lock().unwrap().extend_from_slice(b); Ok(b.len()) }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let buf = SharedBuf::default();
        let mut ctx = Ctx::with_sinks(true, Box::new(buf.clone()), Box::new(std::io::sink()));
        let exit = render_report(&mut ctx, &r).unwrap();
        assert_eq!(exit, Exit::OK);
        let parsed: serde_json::Value = serde_json::from_slice(&buf.0.lock().unwrap()).unwrap();
        assert_eq!(parsed["applied"], true);
    }
}
