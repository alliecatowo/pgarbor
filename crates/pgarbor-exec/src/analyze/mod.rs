//! `VACUUM` and `ANALYZE` (PG `vacuum.c`, `analyze.c`): choose the relations, sample their rows and
//! record the statistics in the catalog.
mod column;
mod extended;
pub(crate) mod sizes;

use std::collections::HashSet;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use pgarbor_catalog::model::stats::*;
use pgarbor_catalog::model::{acl_mode, GeneratedKind, IndexMethod, RelKind, Relation};
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, BoundVacuum, VacuumTarget};
use pgarbor_types::physical::{tuple_size, value_size, HeapLayout};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use self::column::{column_stats, ColumnSpec};
use self::extended::Dimension;
use crate::context::ExecContext;
use crate::index_method::brin;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, IndexDesc, TableDesc};
use crate::{error, eval, perm, ExecResult};

/// One relation to process.
pub struct VacuumWork {
    relation: Oid,
    /// Column names (empty = all).
    columns: Vec<String>,
    /// Also collect the statistics of the whole inheritance tree.
    inherited: bool,
}

pub(crate) fn exec_vacuum(cx: &mut ExecContext, v: &BoundVacuum) -> Result<ExecResult> {
    let tag = if v.vacuum { "VACUUM" } else { "ANALYZE" };
    for work in vacuum_work_list(cx, v)? {
        vacuum_relation(cx, v, &work)?;
    }
    Ok(ExecResult::command(tag))
}

fn info(cx: &mut ExecContext, message: String) {
    cx.notice(PgError::notice(message).with_severity(Severity::Info));
}

fn warning(cx: &mut ExecContext, sqlstate: SqlState, message: String) {
    cx.notice(PgError::new(sqlstate, message).with_severity(Severity::Warning));
}

/// Expand the written targets to partitions and inheritance children and drop what cannot be
/// processed, with PG's warnings.
pub fn vacuum_work_list(cx: &mut ExecContext, v: &BoundVacuum) -> Result<Vec<VacuumWork>> {
    if v.only_database_stats {
        return Ok(Vec::new());
    }
    let verb = if v.vacuum { "vacuum" } else { "analyze" };
    let snap = cx.se.env.snapshot().clone();
    let explicit = !v.targets.is_empty();
    let targets = if explicit {
        v.targets.clone()
    } else {
        let mut all: Vec<Oid> = snap
            .user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable))
            .map(|r| r.oid)
            .collect();
        all.sort_unstable();
        all.into_iter().map(|relation| VacuumTarget { relation, only: true, columns: Vec::new() }).collect()
    };
    let mut out = Vec::new();
    for target in targets {
        let Some(rel) = snap.relation(target.relation) else {
            let name = snap.index(target.relation).map(|i| i.name.clone()).unwrap_or_default();
            warning(cx, SqlState::WARNING, format!("skipping \"{name}\" --- cannot {verb} non-tables or special system tables"));
            continue;
        };
        if !matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
            warning(cx, SqlState::WARNING, format!("skipping \"{}\" --- cannot {verb} non-tables or special system tables", rel.name));
            continue;
        }
        // `expand_vacuum_rel` looks at a named table under a momentary lock: when it cannot get
        // one, nothing derived from that name is processed. Members that can be locked here but
        // not for the work itself are skipped one by one.
        if explicit && v.skip_locked {
            if !cx.txn.lock_relation(rel.oid, LockMode::AccessShare, WaitPolicy::SkipLocked)? {
                let message = format!("skipping {verb} of \"{}\" --- lock not available", rel.name);
                warning(cx, SqlState::LOCK_NOT_AVAILABLE, message);
                continue;
            }
            cx.txn.unlock_relation(rel.oid, LockMode::AccessShare)?;
        }
        check_columns(&rel.name, rel, &target.columns)?;
        let partitioned = rel.kind == RelKind::PartitionedTable;
        if target.only && explicit && partitioned && v.vacuum && !v.analyze {
            warning(cx, SqlState::WARNING, format!("VACUUM ONLY of partitioned table \"{}\" has no effect", rel.name));
            continue;
        }
        // Without ONLY the children are processed after the parent, with all their columns named alike.
        let members = if target.only { vec![rel.oid] } else { snap.inheritance_tree(rel.oid) };
        for oid in members {
            let Some(member) = snap.relation(oid) else { continue };
            match perm::require_relation_privilege(&cx.se, oid, acl_mode::MAINTAIN, &[]) {
                Ok(()) => {}
                Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => {
                    let message = format!("permission denied to {verb} \"{}\", skipping it", member.name);
                    warning(cx, SqlState::WARNING, message);
                    continue;
                }
                Err(e) => return Err(e),
            }
            let inherited = snap.inheritance_tree(oid).len() > 1;
            out.push(VacuumWork { relation: oid, columns: target.columns.clone(), inherited });
        }
    }
    Ok(out)
}

fn check_columns(table: &str, rel: &Relation, columns: &[String]) -> Result<()> {
    let mut seen = HashSet::new();
    for name in columns {
        if !rel.columns.iter().any(|c| !c.dropped && &c.name == name) {
            return Err(PgError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("column \"{name}\" of relation \"{table}\" does not exist"),
            ));
        }
        if !seen.insert(name) {
            return Err(PgError::new(
                SqlState::DUPLICATE_COLUMN,
                format!("column \"{name}\" of relation \"{table}\" appears more than once"),
            ));
        }
    }
    Ok(())
}

/// The sampled rows and physical totals of one heap or an inheritance tree.
struct Rows {
    rows: Vec<Vec<Datum>>,
    total: usize,
    pages: u32,
}

/// Reservoir sampling keeps at most `want` rows, uniformly selected without replacement.
struct Sampler {
    want: usize,
    total: usize,
    rows: Vec<(usize, Vec<Datum>)>,
    rng: StdRng,
}

impl Sampler {
    /// `seed` makes the choice repeatable: the same rows give the same statistics, and plans.
    fn new(want: usize, seed: u64) -> Self {
        Self { want, total: 0, rows: Vec::new(), rng: StdRng::seed_from_u64(seed) }
    }

    fn push(&mut self, row: Vec<Datum>, map: Option<&[Option<usize>]>) {
        let position = self.total;
        self.total += 1;
        if self.want == 0 {
            return;
        }
        let selected = if position < self.want { position } else { self.rng.random_range(0..=position) };
        if selected >= self.want {
            return;
        }
        let row = if let Some(map) = map {
            map.iter().map(|i| i.and_then(|i| row.get(i).cloned()).unwrap_or(Datum::Null)).collect()
        } else {
            row
        };
        if selected == self.rows.len() {
            self.rows.push((position, row));
        } else {
            self.rows[selected] = (position, row);
        }
    }

    /// The sampled rows and the number of all rows.
    fn finish(mut self) -> (Vec<Vec<Datum>>, usize) {
        // Correlation statistics need the sampled rows in physical order.
        self.rows.sort_unstable_by_key(|(position, _)| *position);
        (self.rows.into_iter().map(|(_, row)| row).collect(), self.total)
    }
}

fn read_rows(ex: &mut Executor, td: &TableDesc, sampler: &mut Sampler, map: Option<&[Option<usize>]>) -> Result<u32> {
    let types: Vec<TypeId> = td.cols.iter().map(|c| c.ty).collect();
    let mut layout = HeapLayout::new(100);
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((_, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let size = tuple_size(&ex.se().env, &types, &row)?;
        layout.place(size);
        sampler.push(row, map);
    }
    Ok(layout.pages())
}

/// The rows of `td` alone.
fn own_rows(ex: &mut Executor, td: &TableDesc, want: usize) -> Result<Rows> {
    let mut sampler = Sampler::new(want, u64::from(td.oid));
    let pages = read_rows(ex, td, &mut sampler, None)?;
    let (rows, total) = sampler.finish();
    Ok(Rows { rows, total, pages })
}

/// Sample the rows of `td` and all its descendants, columns matched by name.
fn tree_rows(ex: &mut Executor, snap: &CatalogSnapshot, td: &TableDesc, want: usize) -> Result<Rows> {
    let mut sampler = Sampler::new(want, u64::from(td.oid));
    let mut pages = 0u32;
    for oid in snap.inheritance_tree(td.oid) {
        if snap.relation(oid).is_none_or(|r| !matches!(r.kind, RelKind::Table)) {
            continue;
        }
        if oid != td.oid && !ex.cx.txn.lock_relation(oid, LockMode::AccessShare, WaitPolicy::Block)? {
            return Err(PgError::internal("could not acquire inherited relation lock"));
        }
        let child = tabledesc::build_table_desc(ex.se(), oid)?;
        let map: Vec<Option<usize>> = td
            .cols
            .iter()
            .map(|c| child.cols.iter().position(|k| !c.dropped && !k.dropped && k.name == c.name))
            .collect();
        pages = pages.saturating_add(read_rows(ex, &child, &mut sampler, Some(&map))?);
    }
    let (rows, total) = sampler.finish();
    Ok(Rows { rows, total, pages })
}

fn default_statistics_target(cx: &ExecContext) -> usize {
    cx.se.guc.get("default_statistics_target").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100)
}

/// Which columns are analyzed, with their specifications.
fn column_specs(cx: &ExecContext, td: &TableDesc, columns: &[String], inherited: bool) -> Result<Vec<ColumnSpec>> {
    let default_target = default_statistics_target(cx);
    let rel = cx.se.env.snapshot().relation(td.oid).ok_or_else(|| error::relation_vanished(td.oid))?;
    Ok(rel
        .columns
        .iter()
        .filter(|c| !c.dropped && !matches!(c.generated, Some(GeneratedKind::Virtual)))
        .filter(|c| columns.is_empty() || columns.contains(&c.name))
        .filter_map(|c| {
            let target = c.stat_target.map_or(default_target, |t| usize::try_from(t).unwrap_or(default_target));
            (target > 0).then_some(ColumnSpec {
                attnum: c.attnum,
                inherited,
                ty: c.type_id,
                collation: c.collation,
                target,
                stored: true,
            })
        })
        .collect())
}

fn expression_spec(cx: &ExecContext, attnum: i16, ty: TypeId, inherited: bool, target: usize) -> ColumnSpec {
    let collation = cx.se.env.type_info(ty.oid).map_or(0, |t| t.collation);
    ColumnSpec { attnum, inherited, ty, collation, target, stored: false }
}

fn slot(row: &[Datum], attnum: i16) -> Datum {
    usize::try_from(attnum - 1).ok().and_then(|i| row.get(i)).cloned().unwrap_or(Datum::Null)
}

fn effective_object_target(object: &StatisticExt, specs: &[ColumnSpec], default: usize) -> usize {
    match object.target {
        Some(t) if t >= 0 => usize::try_from(t).unwrap_or(0),
        _ => object.keys.iter().filter_map(|k| specs.iter().find(|s| s.attnum == *k)).map(|s| s.target)
            .max().unwrap_or(default),
    }
}

fn sample_size(cx: &ExecContext, td: &TableDesc, specs: &[ColumnSpec], index_target: Option<usize>) -> usize {
    let default = default_statistics_target(cx);
    let snap = cx.se.env.snapshot();
    specs.iter().map(|s| s.target)
        .chain(snap.statistics_of(td.oid).filter(|_| !specs.is_empty()).map(|o| effective_object_target(o, specs, default)))
        .chain(index_target)
        .filter(|target| *target > 0)
        .max().unwrap_or(0).saturating_mul(300)
}

/// Statistics of the columns and of the extended statistics objects over `data`.
fn analyze_rows(
    cx: &mut ExecContext,
    td: &TableDesc,
    specs: &[ColumnSpec],
    data: Rows,
    inherited: bool,
) -> Result<(Vec<ColumnStats>, Vec<ExtendedStats>)> {
    // PostgreSQL does not collect extended statistics when every selected column is disabled.
    if data.total == 0 || specs.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let snap = cx.se.env.snapshot().clone();
    let total = data.total as f64;
    let objects: Vec<StatisticExt> = snap.statistics_of(td.oid).cloned().collect();
    let default = default_statistics_target(cx);
    let rows = data.rows;
    let mut columns = Vec::with_capacity(specs.len());
    for spec in specs {
        let values: Vec<Datum> = rows.iter().map(|r| slot(r, spec.attnum)).collect();
        columns.push(column_stats(&cx.se.env, spec, &values, total)?);
    }

    let mut built = Vec::new();
    for object in objects {
        if object.keys.iter().any(|k| !specs.iter().any(|s| s.attnum == *k)) {
            let schema = snap.namespace(object.namespace).map(|n| n.name.clone()).unwrap_or_default();
            warning(
                cx,
                SqlState::INVALID_OBJECT_DEFINITION,
                format!(
                    "statistics object \"{schema}.{}\" could not be computed for relation \"{}.{}\"",
                    object.name, td.schema, td.name
                ),
            );
            continue;
        }
        let target = effective_object_target(&object, specs, default);
        if target == 0 {
            continue;
        }
        let mut dims: Vec<Dimension> = object
            .keys
            .iter()
            .filter_map(|k| specs.iter().find(|s| s.attnum == *k))
            .map(|s| Dimension { attr: s.attnum, ty: s.ty, values: rows.iter().map(|r| slot(r, s.attnum)).collect() })
            .collect();
        let mut exprs = Vec::new();
        for (i, stored) in object.exprs.iter().enumerate() {
            let bound = tabledesc::columns_to_input_refs(tabledesc::bind_stored_text(&cx.se, stored, td.oid)?)?;
            let values = evaluate(cx, &bound, &rows)?;
            let attr = -i16::try_from(i + 1).map_err(|_| PgError::internal("too many statistics expressions"))?;
            let spec = expression_spec(cx, attr, bound.ty, inherited, target);
            exprs.push(Some(column_stats(&cx.se.env, &spec, &values, total)?));
            dims.push(Dimension { attr, ty: bound.ty, values });
        }
        let env = &cx.se.env;
        let multi = dims.len() > 1;
        built.push(ExtendedStats {
            statistic: object.oid,
            inherited,
            ndistinct: (multi && object.has_kind(STATS_EXT_NDISTINCT))
                .then(|| extended::ndistinct(env, &dims, total))
                .transpose()?,
            dependencies: (multi && object.has_kind(STATS_EXT_DEPENDENCIES))
                .then(|| extended::dependencies(env, &dims))
                .transpose()?
                .filter(|d| !d.is_empty()),
            mcv: if multi && object.has_kind(STATS_EXT_MCV) {
                extended::mcv(env, &dims, target, total)?
            } else {
                None
            },
            exprs: (!exprs.is_empty()).then_some(exprs),
        });
    }
    Ok((columns, built))
}

fn evaluate(cx: &mut ExecContext, e: &BoundExpr, rows: &[Vec<Datum>]) -> Result<Vec<Datum>> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let mut ticks = 0u32;
    rows.iter()
        .map(|row| {
            ex.tick(&mut ticks)?;
            eval::eval(&mut ex, e, row)
        })
        .collect()
}

/// A sample of the rows of `td` that satisfy `predicate`, and how many do. The rows are read one at
/// a time: a rebuild must not need memory in proportion to the table.
fn matching_rows(cx: &mut ExecContext, td: &TableDesc, predicate: &BoundExpr) -> Result<(Vec<Vec<Datum>>, usize)> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let mut sampler = Sampler::new(SAMPLE_ROWS, u64::from(td.oid));
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((_, row)) = cursor.next(&mut ex, td, None)? {
        ex.tick(&mut ticks)?;
        if eval::eval(&mut ex, predicate, &row)? == Datum::Bool(true) {
            sampler.push(row, None);
        }
    }
    Ok(sampler.finish())
}

/// Rows sampled where no statistics target asks for more (PG `default_statistics_target` 100).
const SAMPLE_ROWS: usize = 30_000;

/// What the estimates of an index are taken from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Scope {
    /// ANALYZE: the sampled rows.
    Sample,
    /// VACUUM: the sampled rows for an index with an entry for every row, else what is stored of the
    /// index. Expressions and predicates are not evaluated again.
    Entries,
    /// The index was just rebuilt: as [`Scope::Entries`], but the methods without one B-tree entry
    /// for each row are measured by evaluating them.
    Rebuilt,
}

impl Scope {
    /// Whether an index is measured by the rows of its table, outside of ANALYZE.
    fn reads_rows(self, idx: &IndexDesc) -> bool {
        is_plain(idx) || (self == Scope::Rebuilt && idx.method != IndexMethod::Btree)
    }

    /// How many rows [`own_rows`] must keep for this scope, outside of ANALYZE.
    fn want(self, td: &TableDesc) -> usize {
        if td.indexes.iter().any(|i| self.reads_rows(i)) {
            SAMPLE_ROWS
        } else {
            0
        }
    }
}

/// An index over columns of all rows: nothing to evaluate, and an entry for every row.
fn is_plain(idx: &IndexDesc) -> bool {
    idx.predicate.is_none() && idx.keys.iter().all(|k| k.expr.is_none())
}

/// `pg_class` estimates and expression statistics of every index of `td`, and its size.
fn index_stats(
    cx: &mut ExecContext, td: &TableDesc, own: &Rows, target: Option<usize>, scope: Scope,
) -> Result<Vec<IndexStats>> {
    let rows = &own.rows;
    let mut out = Vec::new();
    for idx in &td.indexes {
        let has_expr = idx.keys.iter().any(|k| k.expr.is_some());
        // ANALYZE evaluates a partial index's predicate whether or not it collects expression
        // statistics (PG `compute_index_stats`); without one it has nothing to count.
        let from_rows = match scope {
            Scope::Sample => idx.predicate.is_some() || !(rows.is_empty() || (target.is_none() && has_expr)),
            Scope::Entries | Scope::Rebuilt => scope.reads_rows(idx) && (own.total == 0 || !rows.is_empty()),
        };
        if !from_rows {
            out.push(stored_index_stats(cx, td.oid, own, idx)?);
            continue;
        }
        // A rebuilt partial index holds an exact number of entries, which no sample tells.
        let (kept, matching) = match &idx.predicate {
            Some(p) if scope == Scope::Rebuilt => {
                let (kept, matching) = matching_rows(cx, td, p)?;
                (kept, Some(matching))
            }
            Some(p) => {
                let verdicts = evaluate(cx, p, rows)?;
                let kept = rows.iter().zip(verdicts).filter(|(_, v)| *v == Datum::Bool(true)).map(|(r, _)| r.clone());
                (kept.collect(), None)
            }
            None => (rows.clone(), None),
        };
        let entries = matching
            .unwrap_or_else(|| (kept.len() as f64 * own.total as f64 / rows.len().max(1) as f64).ceil() as usize);
        // No rows, or expression keys that are not to be evaluated: only the count is new.
        if scope == Scope::Sample && (rows.is_empty() || (target.is_none() && has_expr)) {
            let stats = stored_index_stats(cx, td.oid, own, idx)?;
            out.push(IndexStats { tuples: entries as f32, ..stats });
            continue;
        }
        let mut columns = Vec::new();
        let mut key_size = 0;
        for (i, key) in idx.keys.iter().enumerate() {
            let values = match (&key.expr, key.column) {
                (Some(e), _) => evaluate(cx, e, &kept)?,
                (None, Some(attnum)) => kept.iter().map(|r| slot(r, attnum)).collect(),
                (None, None) => Vec::new(),
            };
            let mut widths = 0;
            for v in values.iter().filter(|v| !v.is_null()) {
                widths += value_size(&cx.se.env, key.ty.oid, v)?;
            }
            key_size += widths / values.len().max(1);
            if let (Some(target), Some(_), false) = (target, &key.expr, kept.is_empty()) {
                let attnum = i16::try_from(i + 1).map_err(|_| PgError::internal("too many index columns"))?;
                let spec = expression_spec(cx, attnum, key.ty, false, target);
                columns.push(column_stats(&cx.se.env, &spec, &values, entries as f64)?);
            }
        }
        for attnum in idx.include.iter().filter_map(|k| k.column) {
            let mut widths = 0;
            for v in kept.iter().map(|r| slot(r, attnum)).filter(|v| !v.is_null()) {
                let ty = td.col(attnum).map_or(0, |c| c.ty.oid);
                widths += value_size(&cx.se.env, ty, &v)?;
            }
            key_size += widths / kept.len().max(1);
        }
        out.push(IndexStats {
            index: idx.oid,
            pages: index_pages(idx.method, entries as u64, key_size),
            tuples: entries as f32,
            columns,
        });
    }
    Ok(out)
}

/// The estimates of an index whose expressions or predicate are not evaluated again: from its stored
/// entries, or the existing ones for an access method that does not store one entry for each row.
fn stored_index_stats(cx: &ExecContext, table: Oid, own: &Rows, idx: &IndexDesc) -> Result<IndexStats> {
    let (pages, tuples) = if idx.method != IndexMethod::Btree {
        let snap = cx.se.env.snapshot();
        let old = snap.relation_stats(table).and_then(|s| s.index(idx.oid));
        let pages = old.map_or_else(|| index_pages(idx.method, 0, 0), |s| s.pages);
        let tuples = if idx.predicate.is_none() { own.total as f32 } else { old.map_or(0.0, |s| s.tuples) };
        (pages, tuples)
    } else {
        let mut bytes = 0;
        let mut entries = 0;
        for entry in cx.txn.scan_prefix(&idx.oid.to_be_bytes())? {
            let (key, _) = entry?;
            bytes += key.len().saturating_sub(if idx.unique { 4 } else { 12 });
            entries += 1;
        }
        (index_pages(idx.method, entries as u64, bytes / entries.max(1)), entries as f32)
    };
    Ok(IndexStats { index: idx.oid, pages, tuples, columns: Vec::new() })
}

/// Process one item of [`vacuum_work_list`]. Its locks last as long as the transaction: outside a
/// transaction block the session gives every item its own (PG `vacuum`, `use_own_xacts`).
pub fn vacuum_relation(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork) -> Result<()> {
    let oid = work.relation;
    let snap = cx.se.env.snapshot().clone();
    let Some(rel) = snap.relation(oid) else { return Ok(()) };
    let wait = if v.skip_locked { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
    // VACUUM FULL rewrites the table (PG `vacuum_rel`); everything else runs alongside readers and writers.
    let mode = if v.vacuum && v.full { LockMode::AccessExclusive } else { LockMode::ShareUpdateExclusive };
    if !cx.txn.lock_relation(oid, mode, wait)? {
        let verb = if v.vacuum { "vacuum" } else { "analyze" };
        if v.skip_locked {
            let message = format!("skipping {verb} of \"{}\" --- lock not available", rel.name);
            warning(cx, SqlState::LOCK_NOT_AVAILABLE, message);
            return Ok(());
        }
        return Err(error::relation_lock_not_available(&rel.name));
    }
    let partitioned = rel.kind == RelKind::PartitionedTable;
    // VACUUM alone has nothing to do for a partitioned table: its partitions are separate items.
    if partitioned && !v.analyze {
        return Ok(());
    }
    if let Some(database) = &v.verbose {
        // PG vacuum.c / analyze.c: INFO with the qualified name, before the work of the table.
        let schema = snap.namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default();
        if v.vacuum && !partitioned {
            info(cx, format!("vacuuming \"{database}.{schema}.{}\"", rel.name));
        }
        if v.analyze {
            let tree = if partitioned { " inheritance tree" } else { "" };
            info(cx, format!("analyzing \"{schema}.{}\"{tree}", rel.name));
        }
    }
    let started = std::time::Instant::now();
    // PG `do_analyze_rel` / `vacuum_rel`: index expressions, predicates and statistics expressions run as
    // the table's owner in a security-restricted operation, never with the rights of the caller.
    let stats = crate::ctas::with_restricted_search_path(cx, rel.owner, true, |cx| {
        if v.vacuum && !partitioned {
            summarize_brin(cx, oid)?;
        }
        collect(cx, v, work, &snap, partitioned)
    })?;
    let (rows, pages) = (stats.tuples.max(0.0), stats.pages);
    crate::ddl_driver::run_ddl(cx, move |d| d.update_stats(oid, |s| *s = stats))?;
    if let Some(database) = &v.verbose {
        if v.analyze && !partitioned {
            let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            analyze_report(cx, database, schema, &rel.name, f64::from(rows), pages, started);
        }
    }
    Ok(())
}

/// The INFO lines that end PG `ANALYZE VERBOSE` of one table (analyze.c `acquire_sample_rows` and
/// `do_analyze_rel`). Every page is read, core keeps no dead rows, and there are no shared buffers or
/// WAL records to count.
fn analyze_report(
    cx: &mut ExecContext,
    database: &str,
    schema: &str,
    name: &str,
    rows: f64,
    pages: i32,
    started: std::time::Instant,
) {
    let target = cx.se.guc.get("default_statistics_target").and_then(|v| v.parse::<u32>().ok()).unwrap_or(100);
    let sampled = rows.min(f64::from(target) * 300.0);
    info(
        cx,
        format!(
            "\"{name}\": scanned {pages} of {pages} pages, containing {rows:.0} live rows and 0 dead rows; \
             {sampled:.0} rows in sample, {rows:.0} estimated total rows"
        ),
    );
    let elapsed = started.elapsed().as_secs_f64();
    info(
        cx,
        format!(
            "finished analyzing table \"{database}.{schema}.{name}\"\n\
             avg read rate: 0.000 MB/s, avg write rate: 0.000 MB/s\n\
             buffer usage: 0 hits, 0 reads, 0 dirtied\n\
             WAL usage: 0 records, 0 full page images, 0 bytes, 0 buffers full\n\
             system usage: CPU: user: 0.00 s, system: 0.00 s, elapsed: {elapsed:.2} s"
        ),
    );
}

/// Read the rows of one relation and compute what is recorded for it.
fn collect(
    cx: &mut ExecContext,
    v: &BoundVacuum,
    work: &VacuumWork,
    snap: &CatalogSnapshot,
    partitioned: bool,
) -> Result<RelationStats> {
    let oid = work.relation;
    let td = tabledesc::build_table_desc(&cx.se, oid)?;
    let specs = if v.analyze { column_specs(cx, &td, &work.columns, false)? } else { Vec::new() };
    let inherited_specs = if v.analyze && work.inherited { column_specs(cx, &td, &work.columns, true)? } else { Vec::new() };
    // Expression statistics are collected only when the whole table is analyzed.
    let expression_target = (v.analyze && work.columns.is_empty() && td.indexes.iter().any(|idx| idx.keys.iter().any(|key| key.expr.is_some())))
        .then(|| default_statistics_target(cx)).filter(|target| *target > 0);
    // Partial index predicates need a sample even with no column to analyze: PG never samples
    // fewer than 100 rows.
    let predicate_want = if td.indexes.iter().any(|idx| idx.predicate.is_some()) { 100 } else { 0 };
    let scope = match (v.analyze, v.vacuum && v.full) {
        (true, _) => Scope::Sample,
        (false, true) => Scope::Rebuilt,
        (false, false) => Scope::Entries,
    };
    let own_want = match scope {
        Scope::Sample => sample_size(cx, &td, &specs, expression_target).max(predicate_want),
        Scope::Entries | Scope::Rebuilt => scope.want(&td),
    };
    let tree_want = if v.analyze { sample_size(cx, &td, &inherited_specs, None) } else { 0 };
    let (own, tree) = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        let own = if partitioned { None } else { Some(own_rows(&mut ex, &td, own_want)?) };
        let tree = if work.inherited && v.analyze { Some(tree_rows(&mut ex, snap, &td, tree_want)?) } else { None };
        (own, tree)
    };

    let mut stats = snap.relation_stats(oid).map_or_else(|| RelationStats::new(oid), |s| (**s).clone());
    if let Some(own) = own {
        stats.tuples = own.total as f32;
        stats.pages = i32::try_from(own.pages).unwrap_or(i32::MAX);
        if v.vacuum {
            // The new heap of VACUUM FULL has no visibility map yet.
            stats.all_visible = if v.full { 0 } else { stats.pages };
        }
        let mut indexes = index_stats(cx, &td, &own, expression_target, scope)?;
        if scope == Scope::Rebuilt {
            sizes::as_rebuilt(&td, own.pages, &mut indexes);
        }
        for index in &mut indexes {
            if let Some(old) = stats.index(index.index) {
                for column in &old.columns {
                    if !index.columns.iter().any(|new| new.attnum == column.attnum) {
                        index.columns.push(column.clone());
                    }
                }
                index.columns.sort_by_key(|c| c.attnum);
            }
        }
        stats.indexes = indexes;
        if v.analyze {
            let (columns, built) = analyze_rows(cx, &td, &specs, own, false)?;
            columns.into_iter().for_each(|c| stats.put_column(c));
            built.into_iter().for_each(|e| stats.put_extended(e));
        }
    }
    if let Some(tree) = tree {
        if partitioned {
            // A partitioned table holds no storage: only its row count is recorded.
            stats.tuples = tree.total as f32;
            stats.pages = -1;
        }
        let (columns, built) = analyze_rows(cx, &td, &inherited_specs, tree, true)?;
        columns.into_iter().for_each(|c| stats.put_column(c));
        built.into_iter().for_each(|e| stats.put_extended(e));
    }
    Ok(stats)
}

/// VACUUM has no dead rows to remove (core reclaims old versions); what is left is
/// `brinvacuumcleanup`, summarizing the ranges of BRIN indexes that need it.
fn summarize_brin(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let brin_index = |i: &&pgarbor_catalog::model::Index| i.method == IndexMethod::Brin && i.valid;
    if !cx.se.env.snapshot().indexes_of(table).iter().any(|i| brin_index(&i)) {
        return Ok(());
    }
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    for idx in td.indexes.iter().filter(|i| i.method == IndexMethod::Brin) {
        brin::summarize(&mut ex, &td, idx, brin::Ranges::Stale)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Sampler;
    use pgarbor_types::Datum;

    fn sample(rows: Vec<Vec<Datum>>, want: usize) -> Vec<Vec<Datum>> {
        let mut sampler = Sampler::new(want, 1);
        for row in rows {
            sampler.push(row, None);
        }
        sampler.finish().0
    }

    #[test]
    fn sample_keeps_physical_order_and_size() {
        let rows: Vec<Vec<Datum>> = (0..10).map(|i| vec![Datum::Int4(i)]).collect();
        assert_eq!(sample(rows.clone(), 20).len(), 10);
        let picked = sample(rows, 4);
        assert_eq!(picked.len(), 4);
        assert!(picked.windows(2).all(|w| matches!((&w[0][0], &w[1][0]), (Datum::Int4(a), Datum::Int4(b)) if a < b)));
        assert!(sample(vec![vec![Datum::Int4(1)]], 0).is_empty());
        let rows: Vec<_> = (0..60_000).map(|i| vec![Datum::Int4(i % 2)]).collect();
        let picked = sample(rows, 30_000);
        assert!(picked.contains(&vec![Datum::Int4(0)]));
        assert!(picked.contains(&vec![Datum::Int4(1)]));
        let rows: Vec<_> = (0..1_000).map(|i| vec![Datum::Int4(i)]).collect();
        assert_eq!(sample(rows.clone(), 100), sample(rows, 100), "the same rows give the same sample");
    }
}
