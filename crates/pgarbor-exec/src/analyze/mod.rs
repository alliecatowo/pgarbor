//! `VACUUM` and `ANALYZE` (PG `vacuum.c`, `analyze.c`): choose the relations, sample their rows and
//! record the statistics in the catalog.
mod column;
mod extended;
mod foreign;
mod freeze;
mod heap_count;
pub(crate) mod sizes;
pub(crate) mod store;

use std::collections::HashSet;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use pgarbor_catalog::model::stats::*;
use pgarbor_catalog::model::{acl_mode, GeneratedKind, IndexMethod, RelKind, Relation};
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::ObjKind;
use pgarbor_catalog::persist::keys::object_key;
use pgarbor_catalog::builtin::is_shared_relation;
use pgarbor_catalog::vrel;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, BoundVacuum, IndexCleanup};
use pgarbor_types::physical::{btree_dedup_pages, value_size};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use self::column::{column_stats, ColumnSpec};
use self::extended::Dimension;
use crate::context::ExecContext;
use crate::heap_space::{self, Cleanup, HeapSpace, Vacuumed};
use crate::row_order::{self, UsedSlots};
use crate::index_method::{self, brin, compared};
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, IndexDesc, TableDesc};
use crate::{error, eval, perm, relsize, ExecResult};

/// One relation to process.
pub struct VacuumWork {
    pub(super) relation: Oid,
    /// The name the statement gave it. `None` for one found by another way (a partition, a child, every table of
    /// the database): nothing is said when that one is locked or gone by the time it is processed.
    named: Option<String>,
    /// Column names (empty = all).
    pub(super) columns: Vec<String>,
    /// Also collect the statistics of the whole inheritance tree.
    inherited: bool,
    /// VACUUM of this TOAST table, whose owner is `relation`.
    toast: Option<Oid>,
}

pub(crate) fn exec_vacuum(cx: &mut ExecContext, v: &BoundVacuum) -> Result<ExecResult> {
    let tag = if v.vacuum { "VACUUM" } else { "ANALYZE" };
    for work in vacuum_work_list(cx, v)? {
        vacuum_relation(cx, v, &work)?;
    }
    freeze::finish(cx, v)?;
    Ok(ExecResult::command(tag))
}

/// VACUUM that names a TOAST table: its owner's vacuum without the main table.
fn vacuum_toast(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork, toast: Oid) -> Result<()> {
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

/// What VACUUM records once all its relations are done.
pub fn finish_vacuum(cx: &mut ExecContext, v: &BoundVacuum) -> Result<()> {
    freeze::finish(cx, v)
}

pub(super) fn info(cx: &mut ExecContext, message: String) {
    cx.notice(PgError::notice(message).with_severity(Severity::Info));
}

pub(super) fn warning(cx: &mut ExecContext, sqlstate: SqlState, message: String) {
    cx.notice(PgError::new(sqlstate, message).with_severity(Severity::Warning));
}

fn verb(v: &BoundVacuum) -> &'static str {
    if v.vacuum { "vacuum" } else { "analyze" }
}

fn lock_skipped(cx: &mut ExecContext, v: &BoundVacuum, name: &str) {
    let message = format!("skipping {} of \"{name}\" --- lock not available", verb(v));
    warning(cx, SqlState::LOCK_NOT_AVAILABLE, message);
}

/// PG `vacuum_is_permitted_for_relation`: whether the role may process the relation `oid`, with a WARNING that
/// `name` is skipped if not. The owner of the database may process everything but the shared catalogs.
fn is_permitted(cx: &mut ExecContext, v: &BoundVacuum, snap: &CatalogSnapshot, oid: Oid, name: &str) -> Result<bool> {
    let user = cx.se.env.current_user();
    let database = cx.se.env.database();
    let graph = RoleGraph::build(snap, database)?;
    let owns = |owner: Option<Oid>| owner.map_or(Ok(false), |o| graph.has_privs_of_role(user, o));
    if !is_shared_relation(oid) && owns(snap.database(database).map(|d| d.owner))? {
        return Ok(true);
    }
    let permitted = match snap.class(oid) {
        Some(ClassRef::Relation(_)) => match perm::require_relation_privilege(&cx.se, oid, acl_mode::MAINTAIN, &[]) {
            Ok(()) => true,
            Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => false,
            Err(e) => return Err(e),
        },
        Some(ClassRef::Index(_)) => {
            owns(snap.index(oid).and_then(|i| snap.relation(i.table)).map(|r| r.owner))?
        }
        Some(ClassRef::Sequence(_)) => owns(snap.sequence(oid).map(|s| s.owner))?,
        Some(ClassRef::SystemIndex(_)) | None => graph.is_superuser(user),
    };
    if !permitted {
        warning(cx, SqlState::WARNING, format!("permission denied to {} \"{name}\", skipping it", verb(v)));
    }
    Ok(permitted)
}

/// PG `do_analyze_rel` always samples a partitioned table with its inheritance tree (inh), so its row count
/// follows its partitions even when it has none left.
fn is_inherited(snap: &CatalogSnapshot, oid: Oid) -> bool {
    snap.relation(oid).is_some_and(|r| r.kind == RelKind::PartitionedTable) || snap.inheritance_tree(oid).len() > 1
}

/// Expand the written targets to partitions and inheritance children (PG `expand_vacuum_rel`,
/// `get_all_vacuum_rels`). What cannot be processed is found out, and said, by [`vacuum_relation`].
pub fn vacuum_work_list(cx: &mut ExecContext, v: &BoundVacuum) -> Result<Vec<VacuumWork>> {
    if v.only_database_stats {
        return Ok(Vec::new());
    }
    let snap = cx.se.env.snapshot().clone();
    let mut out = Vec::new();
    if v.targets.is_empty() {
        let mut all: Vec<&Relation> = snap
            .user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable))
            .collect();
        all.sort_unstable_by_key(|r| r.oid);
        for (relation, name) in all.into_iter().map(|r| (r.oid, r.name.as_str())) {
            if is_permitted(cx, v, &snap, relation, name)? {
                let inherited = is_inherited(&snap, relation);
                out.push(VacuumWork { relation, named: None, columns: Vec::new(), inherited, toast: None });
            }
        }
        return Ok(out);
    }
    for target in &v.targets {
        let oid = target.relation;
        let name = snap.class_identity(oid).map(|(_, name, _)| name.to_string()).unwrap_or_default();
        if let Some(owner) = snap.toast_owner(oid).filter(|_| v.vacuum) {
            let named = Some(name);
            out.push(VacuumWork { relation: owner.oid, named, columns: Vec::new(), inherited: false, toast: Some(oid) });
            continue;
        }
        // A named table is looked at under a momentary lock: with SKIP_LOCKED, nothing derived from that name is
        // processed when it cannot be had. Members that can be locked here but not for the work itself are
        // skipped one by one.
        let policy = if v.skip_locked { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
        if !cx.txn.lock_relation(oid, LockMode::AccessShare, policy)? {
            if !v.skip_locked {
                return Err(error::relation_lock_not_available(&name));
            }
            lock_skipped(cx, v, &name);
            continue;
        }
        cx.txn.unlock_relation(oid, LockMode::AccessShare)?;
        if is_permitted(cx, v, &snap, oid, &name)? {
            let inherited = is_inherited(&snap, oid);
            let named = Some(name.clone());
            out.push(VacuumWork { relation: oid, named, columns: target.columns.clone(), inherited, toast: None });
        }
        if target.only {
            if v.vacuum && snap.relation(oid).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
                warning(cx, SqlState::WARNING, format!("VACUUM ONLY of partitioned table \"{name}\" has no effect"));
            }
            continue;
        }
        // The children are processed after the parent, with all their columns named alike.
        for child in snap.inheritance_tree(oid).into_iter().filter(|c| *c != oid) {
            let inherited = is_inherited(&snap, child);
            out.push(VacuumWork { relation: child, named: None, columns: target.columns.clone(), inherited, toast: None });
        }
    }
    Ok(out)
}

pub(super) fn check_columns(table: &str, rel: &Relation, columns: &[String]) -> Result<()> {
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
pub(super) struct Rows {
    pub(super) rows: Vec<Vec<Datum>>,
    pub(super) total: usize,
    pub(super) pages: u32,
    pub(super) dead_rows: u64,
    /// Where they are, for one heap.
    pub(super) space: Option<HeapSpace>,
}

/// Reservoir sampling keeps at most `want` rows, uniformly selected without replacement.
pub(super) struct Sampler {
    want: usize,
    total: usize,
    /// Tables sampled so far.
    tables: usize,
    /// Rows by table and slot.
    rows: Vec<((usize, u64), Vec<Datum>)>,
    rng: StdRng,
}

impl Sampler {
    /// `seed` makes the choice repeatable: the same rows give the same statistics, and plans.
    pub(super) fn new(want: usize, seed: u64) -> Self {
        Self { want, total: 0, tables: 0, rows: Vec::new(), rng: StdRng::seed_from_u64(seed) }
    }

    pub(super) fn push(&mut self, slot: u64, row: Vec<Datum>, map: Option<&[Option<usize>]>) {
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
            self.rows.push(((self.tables, slot), row));
        } else {
            self.rows[selected] = ((self.tables, slot), row);
        }
    }

    /// The sampled rows and the number of all rows.
    pub(super) fn finish(mut self) -> (Vec<Vec<Datum>>, usize) {
        // Correlation statistics need the sampled rows in physical order.
        self.rows.sort_unstable_by_key(|(position, _)| *position);
        (self.rows.into_iter().map(|(_, row)| row).collect(), self.total)
    }
}

fn read_rows(
    ex: &mut Executor,
    td: &TableDesc,
    sampler: &mut Sampler,
    map: Option<&[Option<usize>]>,
    mut used: Option<&mut UsedSlots>,
) -> Result<HeapSpace> {
    sampler.tables += 1;
    let removable_before = match used {
        Some(_) => heap_space::vacuum_removable_before(ex.cx, td.oid),
        None => heap_space::removable_before(ex.cx, td.oid),
    };
    heap_space::survey(ex, td, removable_before, |version, row, size| {
        if let Some(used) = &mut used {
            used.add(version, size);
        }
        sampler.push(version.slot, row, map);
    })
}

/// The rows of `td` alone.
fn own_rows(ex: &mut Executor, td: &TableDesc, want: usize, used: Option<&mut UsedSlots>) -> Result<Rows> {
    let mut sampler = Sampler::new(want, u64::from(td.oid));
    let space = read_rows(ex, td, &mut sampler, None, used)?;
    // A system catalog keeps no heap: its rows are the ones its virtual relation produces (PG reads them
    // from the catalog's heap, so ANALYZE samples them the same way).
    if vrel::lookup(td.oid).is_some() {
        for (slot, row) in crate::relsize::produced_rows(ex, td.oid)?.into_iter().enumerate() {
            sampler.push(slot as u64, row, None);
        }
    }
    let (rows, total) = sampler.finish();
    Ok(Rows { rows, total, pages: space.pages, dead_rows: space.dead_rows(), space: Some(space) })
}

/// Sample the rows of `td` and all its descendants, columns matched by name.
fn tree_rows(ex: &mut Executor, snap: &CatalogSnapshot, td: &TableDesc, want: usize) -> Result<Rows> {
    let mut sampler = Sampler::new(want, u64::from(td.oid));
    let mut pages = 0u32;
    let mut dead_rows = 0;
    for oid in ex.cx.se.env.without_other_temp(snap.inheritance_tree(td.oid)) {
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
        let space = read_rows(ex, &child, &mut sampler, Some(&map), None)?;
        pages = pages.saturating_add(space.pages);
        dead_rows += space.dead_rows();
    }
    let (rows, total) = sampler.finish();
    Ok(Rows { rows, total, pages, dead_rows, space: None })
}

fn default_statistics_target(cx: &ExecContext) -> usize {
    cx.se.guc.get("default_statistics_target").and_then(|v| v.parse::<usize>().ok()).unwrap_or(100)
}

/// Which columns are analyzed, with their specifications.
pub(super) fn column_specs(cx: &ExecContext, td: &TableDesc, columns: &[String], inherited: bool) -> Result<Vec<ColumnSpec>> {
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

pub(super) fn sample_size(cx: &ExecContext, td: &TableDesc, specs: &[ColumnSpec], index_target: Option<usize>) -> usize {
    let default = default_statistics_target(cx);
    let snap = cx.se.env.snapshot();
    specs.iter().map(|s| s.target)
        .chain(snap.statistics_of(td.oid).filter(|_| !specs.is_empty()).map(|o| effective_object_target(o, specs, default)))
        .chain(index_target)
        .filter(|target| *target > 0)
        .max().unwrap_or(0).saturating_mul(300)
}

/// Statistics of the columns and of the extended statistics objects over `data`.
pub(super) fn analyze_rows(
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
    while let Some((slot, row)) = cursor.next(&mut ex, td, None)? {
        ex.tick(&mut ticks)?;
        if eval::eval(&mut ex, predicate, &row)? == Datum::Bool(true) {
            sampler.push(slot, row, None);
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
        is_plain(idx) || (self == Scope::Rebuilt && index_method::handles(idx))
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

/// An index, its pages, and those the entries of the live rows need.
type IndexSize = (Oid, u32, u32);

/// The size of `idx` with `entries` entries of `key_size` bytes for the live rows of `own`.
fn index_size(
    cx: &ExecContext, own: &Rows, idx: &IndexDesc, entries: usize, key_size: usize, groups: Option<&[u64]>,
) -> Result<IndexSize> {
    let needed = match groups {
        Some(groups) => btree_dedup_pages(groups.iter().copied(), key_size),
        None => u32::try_from(index_pages(idx.method, entries as u64, key_size)).unwrap_or(0),
    };
    let pages = match &own.space {
        Some(space) => space.index_pages(cx, idx, entries as u64, key_size, groups)?,
        None => needed,
    };
    Ok((idx.oid, pages, needed))
}

/// `pg_class` estimates and expression statistics of every index of `td`, and its size.
fn index_stats(
    cx: &mut ExecContext, td: &TableDesc, own: &Rows, target: Option<usize>, scope: Scope,
) -> Result<(Vec<IndexStats>, Vec<IndexSize>)> {
    let rows = &own.rows;
    let mut out = Vec::new();
    let mut sizes = Vec::new();
    for idx in &td.indexes {
        let has_expr = idx.keys.iter().any(|k| k.expr.is_some());
        // ANALYZE evaluates a partial index's predicate whether or not it collects expression
        // statistics (PG `compute_index_stats`); without one it has nothing to count.
        let from_rows = match scope {
            Scope::Sample => idx.predicate.is_some() || !(rows.is_empty() || (target.is_none() && has_expr)),
            Scope::Entries | Scope::Rebuilt => scope.reads_rows(idx) && (own.total == 0 || !rows.is_empty()),
        };
        if !from_rows {
            let (stats, size) = stored_index_stats(cx, td.oid, own, idx)?;
            out.push(stats);
            sizes.push(size);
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
            let (stats, size) = stored_index_stats(cx, td.oid, own, idx)?;
            out.push(IndexStats { tuples: entries as f32, ..stats });
            sizes.push(size);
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
        let groups = (relsize::deduplicates(&cx.se.env, idx)
            && idx.keys.iter().all(|k| k.expr.is_none())
            && kept.len() == entries
            && !kept.is_empty())
        .then(|| {
            let mut map: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
            for r in &kept {
                *map.entry(relsize::key_hash(&cx.se.env, idx, r, None)?).or_default() += 1;
            }
            Ok::<Vec<u64>, PgError>(map.into_values().collect())
        })
        .transpose()?;
        let size = index_size(cx, own, idx, entries, key_size, groups.as_deref())?;
        sizes.push(size);
        out.push(IndexStats {
            index: idx.oid,
            pages: i32::try_from(size.1).unwrap_or(i32::MAX),
            tuples: entries as f32,
            columns,
        });
    }
    Ok((out, sizes))
}

/// The estimates of an index whose expressions or predicate are not evaluated again: from its stored
/// entries, or the existing ones for an access method that does not store one entry for each row. A
/// compared btree does store one, with its keys in the value.
fn stored_index_stats(cx: &ExecContext, table: Oid, own: &Rows, idx: &IndexDesc) -> Result<(IndexStats, IndexSize)> {
    let (size, tuples) = if index_method::handles(idx) && !idx.is_compared() {
        let snap = cx.se.env.snapshot();
        let old = snap.relation_stats(table).and_then(|s| s.index(idx.oid));
        let pages = u32::try_from(old.map_or_else(|| index_pages(idx.method, 0, 0), |s| s.pages)).unwrap_or(0);
        let tuples = if idx.predicate.is_none() { own.total as f32 } else { old.map_or(0.0, |s| s.tuples) };
        ((idx.oid, pages, pages), tuples)
    } else {
        let mut bytes = 0;
        let mut entries = 0;
        for entry in cx.txn.scan_prefix(&idx.oid.to_be_bytes())? {
            let (key, value) = entry?;
            bytes += if idx.is_compared() {
                let mut width = 0;
                for (v, k) in compared::decode(&value)?.keys.iter().zip(&idx.keys).filter(|(v, _)| !v.is_null()) {
                    width += value_size(&cx.se.env, k.ty.oid, v)?;
                }
                width
            } else {
                key.len().saturating_sub(if idx.unique { 4 } else { 12 })
            };
            entries += 1;
        }
        (index_size(cx, own, idx, entries, bytes / entries.max(1), None)?, entries as f32)
    };
    let pages = i32::try_from(size.1).unwrap_or(i32::MAX);
    Ok((IndexStats { index: idx.oid, pages, tuples, columns: Vec::new() }, size))
}

thread_local! {
    /// PG `vacuum()`'s `in_vacuum`: a session's statements run on one thread.
    static IN_VACUUM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Marks that a VACUUM or ANALYZE runs, until dropped.
struct Running;

impl Running {
    /// A function of an index expression may not start another one.
    fn enter(v: &BoundVacuum) -> Result<Running> {
        if IN_VACUUM.replace(true) {
            let kind = if v.vacuum { "VACUUM" } else { "ANALYZE" };
            let message = format!("{kind} cannot be executed from VACUUM or ANALYZE");
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
        }
        Ok(Running)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        IN_VACUUM.set(false);
    }
}

/// Process one item of [`vacuum_work_list`]. Its locks last as long as the transaction: outside a
/// transaction block the session gives every item its own (PG `vacuum`, `use_own_xacts`).
pub fn vacuum_relation(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork) -> Result<()> {
    let _running = Running::enter(v)?;
    match work.toast {
        Some(toast) => vacuum_toast(cx, v, work, toast),
        None => process(cx, v, work),
    }
}

fn process(cx: &mut ExecContext, v: &BoundVacuum, work: &VacuumWork) -> Result<()> {
    let oid = work.relation;
    // What messages name.
    let shown = work.toast.unwrap_or(oid);
    let snap = cx.se.env.snapshot().clone();
    let wait = if v.skip_locked { WaitPolicy::SkipLocked } else { WaitPolicy::Block };
    // VACUUM FULL rewrites the table (PG `vacuum_rel`); virtual system catalogs (oid < FIRST_NORMAL_OID,
    // which builtin_relation reports as RelKind::Table) are never rewritten and must not take
    // AccessExclusiveLock (which deadlocks with concurrent catalog readers in DDL sessions).
    let mode = if v.vacuum
        && v.full
        && oid >= pgarbor_common::FIRST_NORMAL_OID
        && snap.relation(oid).is_some_and(|r| matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable))
    {
        LockMode::AccessExclusive
    } else {
        LockMode::ShareUpdateExclusive
    };
    if !cx.txn.lock_relation(oid, mode, wait)? {
        let name = snap.class_identity(shown).map(|(_, name, _)| name).unwrap_or_default();
        if !v.skip_locked {
            return Err(error::relation_lock_not_available(name));
        }
        if let Some(name) = &work.named {
            lock_skipped(cx, v, name);
        }
        return Ok(());
    }
    // The holder it waited for may have changed or dropped the relation: look again.
    if cx.txn.catalog_moved_on()? || store::moved_on(cx, oid)? {
        return Err(error::catalog_retry());
    }
    let Some((_, name, kind)) = snap.class_identity(shown) else {
        if let Some(name) = &work.named {
            let message = format!("skipping {} of \"{name}\" --- relation no longer exists", verb(v));
            warning(cx, SqlState::UNDEFINED_TABLE, message);
        }
        return Ok(());
    };
    if !is_permitted(cx, v, &snap, oid, name)? {
        return Ok(());
    }
    if kind == RelKind::ForeignTable && !v.vacuum {
        return foreign::analyze_foreign(cx, v, work, &snap);
    }
    let table = snap.relation(oid).filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable));
    let Some(rel) = table else {
        let message = format!("skipping \"{name}\" --- cannot {} non-tables or special system tables", verb(v));
        warning(cx, SqlState::WARNING, message);
        return Ok(());
    };
    let partitioned = rel.kind == RelKind::PartitionedTable;
    // VACUUM alone has nothing to do for a partitioned table: its partitions are separate items.
    if partitioned && !v.analyze {
        return Ok(());
    }
    // PG `vacuum_rel`: temporary tables are vacuumed by their own backend, never in parallel.
    if v.parallel_workers > 0 && rel.persistence == pgarbor_catalog::model::Persistence::Temp {
        let message = format!(
            "disabling parallel option of vacuum on \"{}\" --- cannot vacuum temporary tables in parallel",
            rel.name
        );
        warning(cx, SqlState(*b"01000"), message);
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
    check_columns(&rel.name, rel, &work.columns)?;
    let started = std::time::Instant::now();
    // PROCESS_MAIN FALSE, and naming the TOAST table, leave the table itself where it is.
    if v.vacuum && v.full && v.process_main && !partitioned {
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
    // VACUUM FULL froze the table when it rewrote it.
    let frozen = if v.vacuum && !v.full && v.process_main && !partitioned {
        let td = tabledesc::build_table_desc(&cx.se, oid)?;
        Some(freeze::table(cx, v, &td)?)
    } else {
        None
    };
    if v.analyze || v.process_main {
        store::store(cx, oid, |s| {
            let kept = (s.frozen_xid, s.freeze_limit);
            *s = stats;
            (s.frozen_xid, s.freeze_limit) = frozen.map_or(kept, |f| (f.frozen_xid, f.freeze_limit));
        })?;
    }
    if let Some(toast) = toast {
        store::store(cx, toast.relation, |s| {
            *s = toast;
            if let Some(f) = frozen {
                (s.frozen_xid, s.freeze_limit) = (f.frozen_xid, f.freeze_limit);
            }
        })?;
    }
    if v.vacuum && v.full && v.process_main && !partitioned {
        crate::utility::rebuild_after_rewrite(cx, oid)?;
        crate::utility::rewritten(cx, oid)?;
        for idx in cx.se.env.snapshot().indexes_of(oid) {
            crate::vector_index::invalidate_node_cache(idx.oid);
        }
    }
    // VACUUM FULL with PROCESS_MAIN FALSE rewrites only the TOAST table: it gets new file nodes.
    if rel.toast.is_some() && v.vacuum && v.full && v.process_toast && !v.process_main && !partitioned {
        crate::utility::rewritten_toast(cx, oid)?;
    }
    // After the catalog: the rebuild of VACUUM FULL takes its lock, which may restart the statement.
    match space {
        SpaceChange::None => {}
        SpaceChange::Vacuumed(outcome, indexes, free) => {
            let outcome = *outcome;
            outcome.apply(cx, &indexes)?;
            if let Some(free) = free {
                row_order::reuse(cx, oid, &free)?;
            }
        }
        SpaceChange::Rewritten(indexes) => {
            for relation in std::iter::once(oid).chain(indexes) {
                crate::heap_space::forget(cx, relation, false)?;
                crate::vector_index::invalidate_node_cache(relation);
            }
        }
    }
    if let Some(database) = &v.verbose
        && v.analyze && !partitioned {
            let schema = snap.namespace(rel.namespace).map(|n| n.name.as_str()).unwrap_or_default();
            analyze_report(cx, database, schema, &rel.name, f64::from(rows), dead_rows, pages, started);
        }
    if let Some(stats) = cx.txn.stats() {
        let elapsed = i64::try_from(started.elapsed().as_micros()).unwrap_or(i64::MAX);
        let (live, dead) = (rows.round() as i64, i64::try_from(dead_rows).unwrap_or(i64::MAX));
        if v.vacuum && v.process_main && !partitioned {
            stats.vacuumed(oid, live, dead, elapsed);
        }
        if let Some(toast) = rel.toast.as_ref().filter(|_| v.vacuum && v.process_toast && !v.full) {
            stats.vacuum_counted(toast.table, elapsed);
        }
        if v.analyze {
            stats.analyzed(oid, live, dead, elapsed);
        }
        // Track PG 18.7 `BAS_VACUUM` buffer strategy I/O for non-temp tables.
        let is_temp = rel.persistence == pgarbor_catalog::model::Persistence::Temp;
        if v.vacuum && v.process_main && !partitioned && !is_temp {
            const PAGE_BYTES: u64 = 8192;
            let rel_pages = u64::from(pages.max(0) as u32);
            if v.full {
                let wal_skip_bytes = cx
                    .se
                    .guc
                    .get("wal_skip_threshold")
                    .and_then(|s| crate::memory_model::bytes(&s.replace(' ', "")))
                    .map_or(2 * 1024 * 1024, |b| b as u64);
                if rel_pages > 0 && rel_pages.saturating_mul(PAGE_BYTES) > wal_skip_bytes {
                    stats.server().mark_cold(stats.scope(), oid, rel_pages);
                }
            } else {
                let ring_pages = cx
                    .se
                    .guc
                    .get("vacuum_buffer_usage_limit")
                    .and_then(|s| crate::memory_model::bytes(&s.replace(' ', "")))
                    .map_or(32u64, |b| (b as u64) / PAGE_BYTES);
                if ring_pages > 0 {
                    let ring_pages = ring_pages.max(16);
                    let pid = cx.se.services.backend_pid();
                    if let Some(cold_pages) = stats.server().take_cold(stats.scope(), oid) {
                        let evictions = cold_pages.min(ring_pages);
                        let reuses = cold_pages.saturating_sub(ring_pages);
                        stats.server().record_io(
                            pid,
                            pgarbor_common::serverstats::IoContext::Vacuum,
                            pgarbor_common::serverstats::ContextIo {
                                reads: cold_pages,
                                read_bytes: cold_pages.saturating_mul(PAGE_BYTES),
                                evictions,
                                reuses,
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    } else if rel_pages > 0 {
                        stats.server().record_io(
                            pid,
                            pgarbor_common::serverstats::IoContext::Vacuum,
                            pgarbor_common::serverstats::ContextIo {
                                hits: rel_pages,
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    }
                }
            }
        }
    }
    // PG `vac_update_relstats` updates the table's `pg_class` row in place, so it waits for a
    // transaction that is changing that row, a GRANT for one.
    if (v.analyze || v.process_main) && !cx.txn.wait_for_inplace_update(&object_key(ObjKind::Relation, oid))? {
        return Ok(());
    }
    // Last, so the schema lock is held only until commit; parallel DDL shares it (`ForShare`).
    if (v.analyze || v.process_main) && cx.se.env.snapshot().has_stale_class_flags(oid) {
        let own = crate::ddl_driver::own_relation(cx, oid)?;
        crate::ddl_driver::with_parallel_ddl(cx, true, |cx| {
            if own || (cx.txn.try_lock_ddl(false)? && !cx.txn.catalog_moved_on()?) { crate::ddl_driver::run_ddl(cx, move |d| d.clear_sticky_flags(oid))?; }
            Ok(())
        })?;
    }
    Ok(())
}

/// The part of VACUUM FULL that queries can see: the rows get new positions (`ctid`). The lock may have
/// been waited for, so the rows are those of the latest commit, not of the statement's snapshot.
fn rewrite(cx: &mut ExecContext, oid: Oid) -> Result<()> {
    let prior = cx.txn.begin_latest_read()?;
    let mut rt = Runtime::default();
    let done = crate::rowstore::renumber_rows(&mut Executor::new(&mut rt, cx), oid, None);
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
    /// With the slots new rows can fill, if VACUUM could tell.
    Vacuumed(Box<Vacuumed>, Vec<IndexSize>, Option<row_order::Room>),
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
    let index_cleanup = |name: &str| {
        v.index_cleanup.unwrap_or_else(|| match option(name).and_then(flag) {
            Some(true) => IndexCleanup::On,
            Some(false) => IndexCleanup::Off,
            None => IndexCleanup::Auto,
        })
    };
    Cleanup {
        main: v.process_main,
        toast: v.process_toast,
        rewrite_toast: v.full && !v.process_main,
        truncate: truncate("vacuum_truncate"),
        truncate_toast: truncate("toast.vacuum_truncate"),
        indexes: index_cleanup("vacuum_index_cleanup"),
        // The TOAST table does not take the setting of its owner.
        toast_indexes: index_cleanup("toast.vacuum_index_cleanup"),
    }
}

/// What VACUUM records for the TOAST table of `owner`: `pages` of it and of its index, for `chunks` rows.
/// The index is counted only when entries of `dead` chunks were removed from it.
fn toast_stats(snap: &CatalogSnapshot, owner: Oid, pages: (u32, u32), chunks: u64, dead: bool) -> Option<RelationStats> {
    let toast = snap.relation(owner)?.toast.clone()?;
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
    work: &VacuumWork,
    snap: &CatalogSnapshot,
    partitioned: bool,
) -> Result<Collected> {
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
    let frees = v.vacuum && !v.full && v.process_main && !partitioned;
    let (mut used, prior) = match if frees { UsedSlots::begin(cx, oid)? } else { None } {
        Some((used, prior)) => (Some(used), prior),
        None => (None, None),
    };
    let own = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        if partitioned { Ok(None) } else { own_rows(&mut ex, &td, own_want, used.as_mut()).map(Some) }
    };
    if let Some(prior) = prior {
        cx.txn.end_latest_read(prior);
    }
    let own = own?;
    let tree = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        if work.inherited && v.analyze { Some(tree_rows(&mut ex, snap, &td, tree_want)?) } else { None }
    };

    let mut stats = snap.relation_stats(oid).map_or_else(|| RelationStats::new(oid), |s| (**s).clone());
    let mut dead_rows = 0;
    let mut change = SpaceChange::None;
    let mut toast = None;
    if let Some(mut own) = own {
        let (mut indexes, index_sizes) = index_stats(cx, &td, &own, expression_target, scope)?;
        dead_rows = own.dead_rows;
        stats.all_visible = own.space.as_ref().map_or(0, |s| i32::try_from(s.visible_pages()).unwrap_or(i32::MAX));
        if let Some(space) = own.space.take().filter(|_| v.vacuum) {
            if v.full && v.process_main {
                // The new TOAST table has not been counted.
                toast = snap.relation(oid).and_then(|r| r.toast.as_ref()).map(|t| RelationStats::new(t.table));
                own.pages = space.compact_pages;
                dead_rows = 0;
                // The new heap has no visibility map yet.
                (stats.all_visible, stats.visible_below) = (0, 0);
                for (index, size) in indexes.iter_mut().zip(&index_sizes) {
                    index.pages = i32::try_from(size.2).unwrap_or(i32::MAX);
                }
                change = SpaceChange::Rewritten(index_sizes.iter().map(|s| s.0).collect());
            } else {
                let outcome = space.vacuum(cx, oid, &cleanup(cx, v, oid))?;
                if v.process_toast {
                    let pages = (outcome.toast_pages, space.toast_pages().1);
                    toast = toast_stats(snap, oid, pages, space.toast_chunks(), outcome.removed_chunks);
                }
                if v.process_main {
                    if !v.analyze {
                        keep_uncounted(&td, &stats, &mut indexes, &outcome);
                    }
                    own.pages = outcome.pages;
                    dead_rows = outcome.dead_rows;
                    stats.all_visible = i32::try_from(outcome.all_visible).unwrap_or(i32::MAX);
                    stats.visible_below = space.visible_after_vacuum();
                }
                let free = used.take().map(|used| used.free(outcome.keeps_dead(), outcome.recent_from()));
                change = SpaceChange::Vacuumed(Box::new(outcome), index_sizes, free);
            }
        }
        stats.tuples = own.total as f32;
        stats.counted_at = cx.txn.rows_written(oid)?;
        stats.pages = i32::try_from(own.pages).unwrap_or(i32::MAX);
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
    Ok(Collected { stats, toast, dead_rows, space: change })
}

/// `brinvacuumcleanup`: summarizing the ranges of BRIN indexes that need it.
fn summarize_brin(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let brin_index = |i: &&pgarbor_catalog::model::Index| i.method == IndexMethod::Brin && i.valid;
    if !cx.se.env.snapshot().indexes_of(table).iter().any(brin_index) {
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

#[cfg(test)] mod analyze_parallel_tests;
#[cfg(test)]
mod tests {
    use super::Sampler;
    use pgarbor_types::Datum;

    fn sample(rows: Vec<Vec<Datum>>, want: usize) -> Vec<Vec<Datum>> {
        let mut sampler = Sampler::new(want, 1);
        for (slot, row) in (1..).zip(rows) {
            sampler.push(slot, row, None);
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
