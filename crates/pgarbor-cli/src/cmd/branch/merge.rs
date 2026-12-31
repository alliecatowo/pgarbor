//! `pgarbor branch merge <src> --into <dst> [--dry-run] [--ours|--theirs]`:
//! three-way schema, row, and sequence merge between two branches using their common ancestor.
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Args;
use serde::Serialize;

use pgarbor::{BranchRef, Database, DiffBase, PgError, Session, SessionOptions, SqlState};
use pgarbor_branches::{
    find_merge_base, CreateOptions, CreateSource, DeleteOptions, MergeBaseSource,
    MergeResolution,
};
use pgarbor_common::BranchId;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::{open, paths};

#[path = "merge_plan.rs"]
mod merge_plan;
use merge_plan::{plan_row_merge, plan_schema_merge, plan_sequence_merge, SequenceMergeInput};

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

fn open_canonical(db: &Database, branch: &BranchRef) -> Result<Session, PgError> {
    let g = |k: &str, v: &str| (k.to_string(), v.to_string());
    let startup_gucs = vec![
        g("search_path", ""), g("datestyle", "ISO, YMD"), g("intervalstyle", "postgres"),
        g("timezone", "UTC"), g("extra_float_digits", "1"), g("bytea_output", "hex"),
    ];
    db.session_on(branch, SessionOptions { startup_gucs, ..SessionOptions::default() })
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
    use pgarbor::{OpenOptions, StatementResult};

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
