//! `VACUUM` and `ANALYZE` (PG `vacuum.c`, `analyze.c`): choose the relations, sample their rows and
//! record the statistics in the catalog.
mod column;
mod extended;
pub(crate) mod sizes;

use std::collections::HashSet;

use pgarbor_catalog::model::stats::*;
use pgarbor_catalog::model::{acl_mode, GeneratedKind, IndexMethod, RelKind, Relation};
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, BoundVacuum, IndexCleanup, VacuumTarget};
use pgarbor_types::physical::{stored_row, value_size};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use self::column::{column_stats, ColumnSpec};
use self::extended::Dimension;
use crate::context::ExecContext;
use crate::heap_space::{Cleanup, HeapSpace, Survey, Vacuumed};
use crate::index_method::brin;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};
use crate::{error, eval, index_key, perm, ExecResult};

/// One relation to process.
struct Work {
    relation: Oid,
    /// Column names (empty = all).
    columns: Vec<String>,
    /// Also collect the statistics of the whole inheritance tree.
    inherited: bool,
    /// VACUUM of this TOAST table, whose owner is `relation`.
    toast: Option<Oid>,
}

pub(crate) fn exec_vacuum(cx: &mut ExecContext, v: &BoundVacuum) -> Result<ExecResult> {
    let tag = if v.vacuum { "VACUUM" } else { "ANALYZE" };
    if !v.only_database_stats {
        for work in work_list(cx, v)? {
            match work.toast {
                Some(toast) => vacuum_toast(cx, v, &work, toast)?,
                None => process(cx, v, &work)?,
            }
        }
    }
    Ok(ExecResult::command(tag))
}

/// VACUUM that names a TOAST table: its owner's vacuum without the main table.
fn vacuum_toast(cx: &mut ExecContext, v: &BoundVacuum, work: &Work, toast: Oid) -> Result<()> {
    let name = cx.se.env.snapshot().relation(toast).map(|r| r.name.clone()).unwrap_or_default();
    if let Some(database) = &v.verbose {
        info(cx, format!("vacuuming \"{database}.pg_toast.{name}\""));
    }
    let only = BoundVacuum { analyze: false, process_main: false, process_toast: true, verbose: None, ..v.clone() };
    process(cx, &only, work)?;
    if v.analyze {
        let message = format!("skipping \"{name}\" --- cannot analyze non-tables or special system tables");
        warning(cx, SqlState::WARNING, message);
    }
    Ok(())
}

fn info(cx: &mut ExecContext, message: String) {
    cx.notice(PgError::notice(message).with_severity(Severity::Info));
}

fn warning(cx: &mut ExecContext, sqlstate: SqlState, message: String) {
    cx.notice(PgError::new(sqlstate, message).with_severity(Severity::Warning));
}

/// Expand the written targets to partitions and inheritance children and drop what cannot be
/// processed, with PG's warnings.
fn work_list(cx: &mut ExecContext, v: &BoundVacuum) -> Result<Vec<Work>> {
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
        if rel.kind == RelKind::ForeignTable && verb == "analyze" {
            return Err(pgarbor_catalog::ddl::foreign::no_access(&snap, rel.oid));
        }
        if let Some(owner) = snap.toast_owner(rel.oid).filter(|_| v.vacuum) {
            out.push(Work { relation: owner.oid, columns: Vec::new(), inherited: false, toast: Some(rel.oid) });
            continue;
        }
        if !matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
            warning(cx, SqlState::WARNING, format!("skipping \"{}\" --- cannot {verb} non-tables or special system tables", rel.name));
            continue;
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
            out.push(Work { relation: oid, columns: target.columns.clone(), inherited, toast: None });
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

/// The rows of one heap (or of an inheritance tree, in the parent's column layout).
struct Rows {
    rows: Vec<Vec<Datum>>,
    total: usize,
    pages: u32,
    dead_rows: u64,
    /// Where they are, for one heap.
    space: Option<HeapSpace>,
}

/// Every `total / want`-th row, in physical order.
fn sample(rows: Vec<Vec<Datum>>, want: usize) -> Vec<Vec<Datum>> {
    let total = rows.len();
    if total <= want {
        return rows;
    }
    let mut taken = 0;
    rows.into_iter()
        .enumerate()
        .filter_map(|(i, row)| {
            let take = taken < want && i * want >= taken * total;
            taken += usize::from(take);
            take.then_some(row)
        })
        .collect()
}

fn read_rows(ex: &mut Executor, td: &TableDesc, rows: &mut Vec<Vec<Datum>>) -> Result<HeapSpace> {
    let types: Vec<TypeId> = td.cols.iter().map(|c| c.ty).collect();
    let mut survey = Survey::open(ex.cx, td)?;
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let (size, chunks) = stored_row(&ex.se().env, &types, &row)?;
        survey.row(ex.cx, rowid, size, chunks)?;
        rows.push(row);
    }
    survey.finish(ex.cx)
}

/// The rows of `td` alone.
fn own_rows(ex: &mut Executor, td: &TableDesc) -> Result<Rows> {
    let mut rows = Vec::new();
    let space = read_rows(ex, td, &mut rows)?;
    Ok(Rows { total: rows.len(), rows, pages: space.pages, dead_rows: space.dead_rows(), space: Some(space) })
}

/// The rows of `td` and all its descendants, columns matched by name.
fn tree_rows(ex: &mut Executor, snap: &CatalogSnapshot, td: &TableDesc) -> Result<Rows> {
    let mut rows = Vec::new();
    let mut pages = 0;
    let mut dead_rows = 0;
    for oid in snap.inheritance_tree(td.oid) {
        if snap.relation(oid).is_none_or(|r| !matches!(r.kind, RelKind::Table)) {
            continue;
        }
        let child = tabledesc::build_table_desc(ex.se(), oid)?;
        let map: Vec<Option<usize>> = td
            .cols
            .iter()
            .map(|c| child.cols.iter().position(|k| !c.dropped && !k.dropped && k.name == c.name))
            .collect();
        let mut own = Vec::new();
        let space = read_rows(ex, &child, &mut own)?;
        pages += space.pages;
        dead_rows += space.dead_rows();
        rows.extend(own.into_iter().map(|row| -> Vec<Datum> {
            map.iter().map(|i| i.and_then(|i| row.get(i).cloned()).unwrap_or(Datum::Null)).collect()
        }));
    }
    Ok(Rows { total: rows.len(), rows, pages, dead_rows, space: None })
}

/// Which columns are analyzed, with their specifications.
fn column_specs(cx: &ExecContext, td: &TableDesc, columns: &[String], inherited: bool) -> Result<Vec<ColumnSpec>> {
    let default_target =
        cx.se.guc.get("default_statistics_target").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100);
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

/// Statistics of the columns and of the extended statistics objects over `data`.
fn analyze_rows(
    cx: &mut ExecContext,
    td: &TableDesc,
    specs: &[ColumnSpec],
    data: Rows,
    inherited: bool,
) -> Result<(Vec<ColumnStats>, Vec<ExtendedStats>)> {
    if data.total == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let snap = cx.se.env.snapshot().clone();
    let total = data.total as f64;
    let objects: Vec<StatisticExt> = snap.statistics_of(td.oid).cloned().collect();
    let max_target = specs
        .iter()
        .map(|s| s.target)
        .chain(objects.iter().filter_map(|o| o.target.and_then(|t| usize::try_from(t).ok())))
        .max()
        .unwrap_or(100);
    let rows = sample(data.rows, max_target.saturating_mul(300));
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
        let target = match object.target {
            Some(t) if t >= 0 => usize::try_from(t).unwrap_or(0),
            _ => object.keys.iter().filter_map(|k| specs.iter().find(|s| s.attnum == *k)).map(|s| s.target).max()
                .unwrap_or(max_target),
        };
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

/// An index, its pages, and those the entries of the live rows need.
type IndexSize = (Oid, u32, u32);

/// `pg_class` estimates and expression statistics of every index of `td`, and its size.
fn index_stats(
    cx: &mut ExecContext,
    td: &TableDesc,
    own: &Rows,
    target: Option<usize>,
) -> Result<(Vec<IndexStats>, Vec<IndexSize>)> {
    let rows = own.rows.as_slice();
    let mut out = Vec::new();
    let mut sizes = Vec::new();
    for idx in &td.indexes {
        let mut kept = Vec::new();
        match &idx.predicate {
            Some(p) => {
                let verdicts = evaluate(cx, p, rows)?;
                kept.extend(rows.iter().zip(verdicts).filter(|(_, v)| *v == Datum::Bool(true)).map(|(r, _)| r.clone()));
            }
            None => kept.extend_from_slice(rows),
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
                columns.push(column_stats(&cx.se.env, &spec, &values, kept.len() as f64)?);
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
        let entries = kept.len();
        let needed = index_pages(idx.method, entries as u64, key_size);
        let pages = match &own.space {
            Some(space) => space.index_pages(cx, idx, entries as u64, key_size)?,
            None => u32::try_from(needed).unwrap_or(0),
        };
        sizes.push((idx.oid, pages, u32::try_from(needed).unwrap_or(0)));
        out.push(IndexStats {
            index: idx.oid,
            pages: i32::try_from(pages).unwrap_or(i32::MAX),
            tuples: entries as f32,
            columns,
        });
    }
    Ok((out, sizes))
}

fn process(cx: &mut ExecContext, v: &BoundVacuum, work: &Work) -> Result<()> {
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
    if v.vacuum && v.full && !partitioned {
        rewrite(cx, oid)?;
    }
    // PG `do_analyze_rel` / `vacuum_rel`: index expressions, predicates and statistics expressions run as
    // the table's owner in a security-restricted operation, never with the rights of the caller.
    let stats = crate::ctas::with_restricted_search_path(cx, rel.owner, true, |cx| {
        if v.vacuum && v.process_main && !partitioned {
            summarize_brin(cx, oid)?;
        }
        collect(cx, v, work, &snap, partitioned)
    })?;
    let Collected { stats, toast, dead_rows, space } = stats;
    let (rows, pages) = (stats.tuples.max(0.0), stats.pages);
    if v.analyze || v.process_main {
        crate::ddl_driver::run_ddl(cx, move |d| d.update_stats(oid, |s| *s = stats))?;
    }
    if let Some(toast) = toast {
        crate::ddl_driver::run_ddl(cx, move |d| d.update_stats(toast.relation, |s| *s = toast))?;
    }
    // After the catalog: taking its lock may restart the statement, which must not have written yet.
    match space {
        SpaceChange::None => {}
        SpaceChange::Vacuumed(outcome, indexes) => outcome.apply(cx, &indexes)?,
        SpaceChange::Rewritten(indexes) => {
            for relation in std::iter::once(oid).chain(indexes) {
                crate::heap_space::forget(cx, relation, false)?;
            }
        }
    }
    if let Some(database) = &v.verbose {
        if v.analyze && !partitioned {
            let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            analyze_report(cx, database, schema, &rel.name, f64::from(rows), dead_rows, pages, started);
        }
    }
    Ok(())
}

/// The part of VACUUM FULL that queries can see: the rows get new positions (`ctid`). The lock may have
/// been waited for, so the rows are those of the latest commit, not of the statement's snapshot.
fn rewrite(cx: &mut ExecContext, oid: Oid) -> Result<()> {
    let prior = cx.txn.begin_latest_read()?;
    let mut rt = Runtime::default();
    let done = crate::rowstore::renumber_rows(&mut Executor::new(&mut rt, cx), oid);
    if let Some(prior) = prior {
        cx.txn.end_latest_read(prior);
    }
    done
}

/// The INFO lines that end PG `ANALYZE VERBOSE` of one table (analyze.c `acquire_sample_rows` and
/// `do_analyze_rel`). Every page is read, and there are no shared buffers or WAL records to count.
#[allow(clippy::too_many_arguments)]
fn analyze_report(
    cx: &mut ExecContext,
    database: &str,
    schema: &str,
    name: &str,
    rows: f64,
    dead_rows: u64,
    pages: i32,
    started: std::time::Instant,
) {
    let target = cx.se.guc.get("default_statistics_target").and_then(|v| v.parse::<u32>().ok()).unwrap_or(100);
    let sampled = rows.min(f64::from(target) * 300.0);
    info(
        cx,
        format!(
            "\"{name}\": scanned {pages} of {pages} pages, containing {rows:.0} live rows and {dead_rows} dead rows; \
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

/// What VACUUM changes in the space of a table, to be written after the statistics.
enum SpaceChange {
    None,
    Vacuumed(Vacuumed, Vec<IndexSize>),
    /// New storage for the table and these indexes.
    Rewritten(Vec<Oid>),
}

struct Collected {
    stats: RelationStats,
    /// Of the TOAST table, when VACUUM cleaned it.
    toast: Option<RelationStats>,
    dead_rows: u64,
    space: SpaceChange,
}

/// What the options of the command, those of the table and the settings make VACUUM do (PG `vacuum_rel`).
fn cleanup(cx: &ExecContext, v: &BoundVacuum, table: Oid) -> Cleanup {
    let options = cx.se.env.snapshot().relation(table).map(|r| r.options.clone()).unwrap_or_default();
    let option = |name: &str| options.iter().find_map(|o| o.strip_prefix(name)?.strip_prefix('='));
    let flag = pgarbor_catalog::index_am::parse_bool_option;
    let setting = cx.se.guc.get("vacuum_truncate").and_then(|t| flag(&t)).unwrap_or(true);
    let truncate = |name: &str| v.truncate.or_else(|| option(name).and_then(flag)).unwrap_or(setting);
    Cleanup {
        main: v.process_main,
        toast: v.process_toast,
        truncate: truncate("vacuum_truncate"),
        // VACUUM FULL without PROCESS_MAIN rewrites the TOAST table alone.
        truncate_toast: v.full || truncate("toast.vacuum_truncate"),
        indexes: v.index_cleanup.unwrap_or_else(|| match option("vacuum_index_cleanup").and_then(flag) {
            Some(true) => IndexCleanup::On,
            Some(false) => IndexCleanup::Off,
            None => IndexCleanup::Auto,
        }),
    }
}

/// What VACUUM records for the TOAST table of `owner`: `pages` of it and of its index, for `chunks` rows.
/// The index is counted only when entries of `dead` chunks were removed from it.
fn toast_stats(snap: &CatalogSnapshot, owner: Oid, pages: (u32, u32), chunks: u64, dead: bool) -> Option<RelationStats> {
    let toast = snap.relation(owner)?.toast?;
    let count = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
    let mut stats = snap.relation_stats(toast.table).map_or_else(|| RelationStats::new(toast.table), |s| (**s).clone());
    stats.pages = count(pages.0);
    stats.tuples = chunks as f32;
    stats.all_visible = stats.pages;
    if dead {
        stats.indexes = vec![IndexStats { index: toast.index, pages: count(pages.1), tuples: chunks as f32, columns: Vec::new() }];
    }
    Some(stats)
}

/// VACUUM without ANALYZE counts an index only if its access method looked at it: btree and hash do so to
/// remove entries, the others at every VACUUM that includes the indexes. The rest keep their record, if any.
fn keep_uncounted(td: &TableDesc, old: &RelationStats, indexes: &mut Vec<IndexStats>, outcome: &Vacuumed) {
    indexes.retain_mut(|stats| {
        let counted = match td.index(stats.index).map(|i| i.method) {
            Some(IndexMethod::Btree | IndexMethod::Hash) => outcome.removed_entries,
            Some(IndexMethod::Brin) | None => true,
            Some(_) => outcome.scanned_indexes,
        };
        if counted {
            return true;
        }
        let Some(kept) = old.index(stats.index) else { return false };
        (stats.pages, stats.tuples) = (kept.pages, kept.tuples);
        true
    });
}

/// Read the rows of one relation and compute what is recorded for it.
fn collect(
    cx: &mut ExecContext,
    v: &BoundVacuum,
    work: &Work,
    snap: &CatalogSnapshot,
    partitioned: bool,
) -> Result<Collected> {
    let oid = work.relation;
    let td = tabledesc::build_table_desc(&cx.se, oid)?;
    let (own, tree) = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        let own = if partitioned { None } else { Some(own_rows(&mut ex, &td)?) };
        let tree = if work.inherited && v.analyze { Some(tree_rows(&mut ex, snap, &td)?) } else { None };
        (own, tree)
    };

    let mut stats = snap.relation_stats(oid).map_or_else(|| RelationStats::new(oid), |s| (**s).clone());
    let specs = if v.analyze { column_specs(cx, &td, &work.columns, false)? } else { Vec::new() };
    let mut dead_rows = 0;
    let mut change = SpaceChange::None;
    let mut toast = None;
    if let Some(mut own) = own {
        // Expression statistics are collected only when the whole table is analyzed.
        let expression_target = (v.analyze && work.columns.is_empty()).then_some(100);
        let (mut indexes, index_sizes) = index_stats(cx, &td, &own, expression_target)?;
        dead_rows = own.dead_rows;
        if let Some(space) = own.space.take().filter(|_| v.vacuum) {
            if v.full && v.process_main {
                // The new TOAST table has not been counted.
                toast = snap.relation(oid).and_then(|r| r.toast).map(|t| RelationStats::new(t.table));
                own.pages = space.compact_pages;
                dead_rows = 0;
                // The new heap has no visibility map yet.
                stats.all_visible = 0;
                for (index, size) in indexes.iter_mut().zip(&index_sizes) {
                    index.pages = i32::try_from(size.2).unwrap_or(i32::MAX);
                }
                change = SpaceChange::Rewritten(index_sizes.iter().map(|s| s.0).collect());
            } else {
                let outcome = space.vacuum(cx, oid, &cleanup(cx, v, oid))?;
                if v.process_toast {
                    let pages = (outcome.toast_pages, space.toast_pages().1);
                    toast = toast_stats(snap, oid, pages, space.toast_chunks(), space.has_dead_chunks());
                }
                if v.process_main {
                    if !v.analyze {
                        keep_uncounted(&td, &stats, &mut indexes, &outcome);
                    }
                    own.pages = outcome.pages;
                    dead_rows = outcome.dead_rows;
                    stats.all_visible = i32::try_from(outcome.all_visible).unwrap_or(i32::MAX);
                }
                change = SpaceChange::Vacuumed(outcome, index_sizes);
            }
        }
        stats.tuples = own.total as f32;
        stats.pages = i32::try_from(own.pages).unwrap_or(i32::MAX);
        if v.vacuum && v.full && !v.analyze {
            sizes::as_rebuilt(&td, own.pages, &mut indexes);
        }
        if expression_target.is_none() {
            for index in &mut indexes {
                if let Some(old) = stats.index(index.index) {
                    index.columns.clone_from(&old.columns);
                }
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
        let specs = column_specs(cx, &td, &work.columns, true)?;
        let (columns, built) = analyze_rows(cx, &td, &specs, tree, true)?;
        columns.into_iter().for_each(|c| stats.put_column(c));
        built.into_iter().for_each(|e| stats.put_extended(e));
    }
    Ok(Collected { stats, toast, dead_rows, space: change })
}

/// `brinvacuumcleanup`: summarizing the ranges of BRIN indexes that need it.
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
    use super::sample;
    use pgarbor_types::Datum;

    #[test]
    fn sample_keeps_physical_order_and_size() {
        let rows: Vec<Vec<Datum>> = (0..10).map(|i| vec![Datum::Int4(i)]).collect();
        assert_eq!(sample(rows.clone(), 20).len(), 10);
        let picked = sample(rows, 4);
        assert_eq!(picked, [0, 3, 5, 8].map(|i| vec![Datum::Int4(i)]).to_vec());
    }
}
