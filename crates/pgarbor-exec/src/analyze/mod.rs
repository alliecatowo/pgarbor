//! `VACUUM` and `ANALYZE` (PG `vacuum.c`, `analyze.c`): choose the relations, sample their rows and
//! record the statistics in the catalog.
mod column;
mod cost_delay;
mod extended;
mod foreign;
mod freeze;
mod heap_count;
mod vacuum_rel;
pub(crate) mod sizes;
pub(crate) mod store;

use std::collections::HashSet;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use pgarbor_catalog::model::stats::*;
use pgarbor_catalog::model::{acl_mode, GeneratedKind, RelKind, Relation};
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::builtin::is_shared_relation;
use pgarbor_catalog::vrel;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundExpr, BoundVacuum};
use pgarbor_types::physical::{btree_dedup_pages, value_size};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use self::column::{column_stats, ColumnSpec};
use self::extended::Dimension;
use crate::context::ExecContext;
use crate::heap_space::{self, HeapSpace};
use crate::row_order::UsedSlots;
use crate::index_method::{self, compared};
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

pub use self::vacuum_rel::vacuum_relation;

#[cfg(test)] mod analyze_parallel_tests;
#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
