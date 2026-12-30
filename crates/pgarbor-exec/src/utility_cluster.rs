//! Maintenance statement dispatch (`CLUSTER`, `REINDEX`, `CHECKPOINT`) and table clustering.
use std::collections::BTreeMap;
use std::ops::Bound;

use pgarbor_catalog::builtin;
use pgarbor_catalog::model::{acl_mode, IndexMethod, RelKind};
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::LockMode as CoreLockMode;
use pgarbor_sql::ir::MaintenanceKind;
use pgarbor_types::geometry::Geo;
use pgarbor_types::physical::{stored_row, HeapLayout};
use pgarbor_types::Datum;

use crate::analyze::sizes;
use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::gist_order;
use crate::heap_space::stored_columns;
use crate::index_key;
use crate::index_maint;
use crate::index_method::compared;
use crate::perm;
use crate::result::ExecResult;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc;
use crate::toast;
use crate::txn::kv_scan_vec;

use super::reindex::{partition_items, rebuild_after_rewrite, reindex, reindex_tablespace, rewritten};

pub fn exec_maintenance(
    cx: &mut ExecContext,
    kind: MaintenanceKind,
    targets: &[Oid],
    tablespace: Option<&str>,
) -> Result<ExecResult> {
    require_maintenance_rights(cx, kind, targets)?;
    match kind {
        MaintenanceKind::Cluster { verbose } => {
            for &oid in targets {
                crate::rel_locks::lock_relation(cx, oid, CoreLockMode::AccessExclusive)?;
            }
            cluster(cx, targets, verbose)
        }
        MaintenanceKind::Checkpoint => {
            require_checkpoint_privilege(cx)?;
            let log_cp = cx.se.guc.get("log_checkpoints").as_deref() == Some("on");
            let t0 = log_cp.then(pgarbor_common::time::Instant::now);
            if log_cp {
                cx.se.services.server_log("LOG:  checkpoint starting: immediate force wait");
            }
            // Every commit is durable already: the checkpoint that was asked for is complete.
            if let Some(stats) = cx.txn.stats() {
                stats.server().checkpoint();
            }
            if let Some(t0) = t0 {
                let secs = t0.elapsed().as_secs_f64();
                cx.se.services.server_log(&format!(
                    "LOG:  checkpoint complete: wrote 0 buffers (0.0%), wrote 0 SLRU buffers; 0 WAL file(s) added, 0 removed, 0 recycled; write={secs:.3} s, sync=0.000 s, total={secs:.3} s; sync files=0, longest=0.000 s, average=0.000 s; distance=0 kB, estimate=0 kB; lsn=0/00000000, redo lsn=0/00000000"
                ));
            }
            Ok(ExecResult::command("CHECKPOINT"))
        }
        // Every relation such a command names is one of the system, and those stay where they are.
        MaintenanceKind::ReindexMultiple("REINDEX SYSTEM") if tablespace.is_some() => {
            reindex_tablespace(cx, tablespace)?;
            let e = PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "cannot move system relations, skipping all");
            cx.notice(e.with_severity(Severity::Warning));
            Ok(ExecResult::command("REINDEX"))
        }
        MaintenanceKind::Reindex => reindex(cx, targets, false, false, tablespace),
        MaintenanceKind::ReindexMultiple(_) => reindex(cx, targets, false, true, tablespace),
        MaintenanceKind::ReindexConcurrently { multiple } => reindex(cx, targets, true, multiple, tablespace),
        MaintenanceKind::ReindexEmptySchema { concurrently, catalogs } => {
            reindex_tablespace(cx, tablespace)?;
            if concurrently && catalogs {
                let warning = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot reindex system catalogs concurrently, skipping all");
                cx.notice(warning.with_severity(Severity::Warning));
            }
            Ok(ExecResult::command("REINDEX"))
        }
        MaintenanceKind::ReindexNotOwner { schema, .. } => {
            let snap = cx.se.env.snapshot();
            let (what, name) = match schema {
                Some(schema) => ("schema", snap.namespace(schema).map(|n| n.name.clone())),
                None => ("database", snap.database(cx.se.env.database()).map(|d| d.name.clone())),
            };
            Err(pgarbor_catalog::errors::must_be_owner(what, &name.unwrap_or_default()))
        }
    }
}

/// The rights CLUSTER and REINDEX ask for before they lock anything (PG
/// `RangeVarCallbackMaintainsTable`, `RangeVarCallbackForReindexIndex`, `ReindexMultipleTables`):
/// MAINTAIN on the named table or on the table of the named index, or, for a whole database,
/// ownership of it or the privileges of `pg_maintain`. REINDEX SCHEMA is checked by the binder.
fn require_maintenance_rights(cx: &ExecContext, kind: MaintenanceKind, targets: &[Oid]) -> Result<()> {
    let multiple = match kind {
        MaintenanceKind::Cluster { .. } | MaintenanceKind::Reindex => false,
        MaintenanceKind::ReindexConcurrently { multiple } => multiple,
        MaintenanceKind::ReindexMultiple(_) => true,
        _ => return Ok(()),
    };
    let snap = cx.se.env.snapshot();
    if multiple {
        // A schema comes with its tables; a database or the system catalogs with none.
        if !targets.is_empty() {
            return Ok(());
        }
        let user = cx.se.env.current_user();
        let graph = pgarbor_catalog::acl::RoleGraph::build(snap, cx.se.env.database())?;
        let name = cx.se.services.database_name();
        let owner = snap.database_by_name(&name).map(|d| d.owner);
        let allowed = graph.is_superuser(user)
            || graph.has_privs_of_role(user, PG_MAINTAIN_ROLE)?
            || match owner {
                Some(owner) => graph.has_privs_of_role(user, owner)?,
                None => false,
            };
        return if allowed { Ok(()) } else { Err(pgarbor_catalog::errors::must_be_owner("database", &name)) };
    }
    let Some(&target) = targets.first() else { return Ok(()) };
    match snap.class(target) {
        Some(ClassRef::Index(idx_oid)) => match snap.index(idx_oid) {
            Some(index) => perm::require_relation_privilege(&cx.se, index.table, acl_mode::MAINTAIN, &[]).map_err(|e| {
                if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE {
                    pgarbor_catalog::errors::permission_denied_for("index", &index.name)
                } else {
                    e
                }
            }),
            None => perm::require_relation_privilege(&cx.se, target, acl_mode::MAINTAIN, &[]),
        },
        Some(ClassRef::SystemIndex(_)) => {
            let table = builtin::system_rel(target).and_then(builtin::table_of_index).unwrap_or(target);
            let name = snap.class_identity(target).map(|c| c.1.to_string()).unwrap_or_default();
            perm::require_relation_privilege(&cx.se, table, acl_mode::MAINTAIN, &[]).map_err(|e| {
                if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE {
                    pgarbor_catalog::errors::permission_denied_for("index", &name)
                } else {
                    e
                }
            })
        }
        _ => perm::require_relation_privilege(&cx.se, target, acl_mode::MAINTAIN, &[]),
    }
}

/// CLUSTER: `targets` is `[table]` (plain) or `[table, index]` (`USING index`). The chosen index
/// becomes the table's `indisclustered` index and clears the flag on its siblings (cluster.c
/// `mark_index_clustered`), which is what a later plain `CLUSTER table` looks up. The rows of each
/// table are then stored in that index's order. Without targets, every table with a clustered index is
/// processed.
fn cluster(cx: &mut ExecContext, targets: &[Oid], verbose: bool) -> Result<ExecResult> {
    if let Some(&table) = targets.first() {
        crate::temp::check_not_other_temp(&cx.se.env, table, "cluster")?;
        crate::after::check_not_in_use(cx, cx.se.env.snapshot(), table, "CLUSTER")?;
    }
    // The leaf partitions of a partitioned table that the role may MAINTAIN.
    let mut partitions: Option<Vec<Oid>> = None;
    if let &[table, index] = targets {
        // A partitioned table keeps no flag of its own: each leaf partition marks its part of `index`.
        let snap = cx.se.env.snapshot().clone();
        let mut marks = Vec::new();
        if snap.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
            let mut leaves = Vec::new();
            partition_items(&snap, table, Some(index), &mut leaves)?;
            for leaf in &leaves {
                let Some(&index) = leaf.indexes.first() else { continue };
                if may_cluster(cx, &snap, leaf.table)? {
                    marks.push((leaf.table, index));
                }
            }
            partitions = Some(marks.iter().map(|m| m.0).collect());
        } else {
            marks.push((table, index));
        }
        for &(leaf, _) in marks.iter().filter(|m| m.0 != table) {
            crate::rel_locks::lock_relation(cx, leaf, CoreLockMode::AccessExclusive)?;
        }
        let snap = cx.se.env.snapshot();
        let changes: Vec<(Oid, bool)> = marks
            .iter()
            .flat_map(|&(table, index)| {
                snap.indexes_of(table)
                    .into_iter()
                    // A TOAST index is derived from its owner and stored nowhere, so its flag has no row to change.
                    .filter(|i| !snap.toast_indexes().any(|t| t.oid == i.oid))
                    .filter(move |i| i.clustered != (i.oid == index))
                    .map(move |i| (i.oid, i.oid == index))
            })
            .collect();
        if !changes.is_empty() {
            run_ddl(cx, move |d| {
                for (oid, flag) in changes {
                    d.update_index(oid, |i| {
                        i.clustered = flag;
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
    }
    let snap = cx.se.env.snapshot().clone();
    // PG `cluster_rel` of each partition; a partitioned table has no storage of its own.
    let tables = match (partitions, targets.first()) {
        (Some(partitions), _) => partitions,
        (None, Some(&table)) => storage_members(&snap, table),
        (None, None) => clustered_tables(cx, &snap)?,
    };
    for table in tables {
        // CLUSTER of every clustered table passes over those of other sessions.
        if crate::temp::is_other_temp(&cx.se.env, table) {
            continue;
        }
        crate::rel_locks::lock_relation(cx, table, CoreLockMode::AccessExclusive)?;
        cx.txn.ensure_rewrite_snapshot(&[table])?;
        cluster_table(cx, table, verbose)?;
        sizes::cluster(cx, table)?;
        rebuild_after_rewrite(cx, table)?;
        rewritten(cx, table)?;
    }
    Ok(ExecResult::command("CLUSTER"))
}

/// PG `copy_table_data`: store the rows of `table` in the order of its clustered index. The row ids of
/// the table are kept and handed out again in index order, their slots (`ctid`) are numbered from 1, then
/// the indexes are rebuilt. A GiST index has no order of its own here, so its table keeps the order it
/// has.
fn cluster_table(cx: &mut ExecContext, table: Oid, verbose: bool) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let Some(index) = snap.indexes_of(table).iter().find(|i| i.clustered).map(|i| i.oid) else {
        return Ok(());
    };
    let (Some(rel), Some(index)) = (snap.relation(table), snap.index(index)) else {
        return Ok(());
    };
    let name = format!("{}.{}", snap.namespace(rel.namespace).map_or("", |n| n.name.as_str()), rel.name);
    if verbose {
        // PG `plan_cluster_use_sort` compares costs. Approximated here: a btree is scanned while the
        // table has never been measured and sorted afterwards.
        let measured = snap.relation_stats(table).is_some_and(|s| s.tuples >= 0.0);
        let btree = index.method == IndexMethod::Btree;
        let how = if cluster_sorts(&cx.se, btree) || (btree && measured) {
            "sequential scan and sort".to_string()
        } else {
            format!("index scan on \"{}\"", index.name)
        };
        let message = format!("clustering \"{name}\" using {how}");
        cx.notice(PgError::notice(message).with_severity(Severity::Info));
    }
    let started = std::time::Instant::now();
    let td = tabledesc::build_table_desc(&cx.se, table)?;
    let (rows, pages) = {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        reorder_rows(&mut ex, &td, index.oid)?
    };
    if verbose {
        // Old row versions are reclaimed by core, so a rewrite never meets a dead one.
        let message = format!("\"{name}\": found 0 removable, {rows} nonremovable row versions in {pages} pages");
        let detail = format!(
            "0 dead row versions cannot be removed yet.\nCPU: user: 0.00 s, system: 0.00 s, elapsed: {:.2} s.",
            started.elapsed().as_secs_f64()
        );
        cx.notice(PgError::notice(message).with_detail(detail).with_severity(Severity::Info));
    }
    Ok(())
}

/// A row that CLUSTER moves as it is.
struct ClusteredRow {
    version: pgarbor_common::RowHeader,
    values: Vec<pgarbor_common::LongValue>,
    row: Vec<Datum>,
}

/// Move the rows of `td` into the order of its btree or point GiST index `index`. Returns the number of rows and
/// the pages they filled before.
fn reorder_rows(ex: &mut Executor, td: &tabledesc::TableDesc, index: Oid) -> Result<(usize, u32)> {
    let columns = stored_columns(td);
    let mut layout = HeapLayout::new(100);
    let mut rows: BTreeMap<u64, ClusteredRow> = BTreeMap::new();
    let mut cursor = rowstore::HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    while let Some((rowid, version, row)) = cursor.next_version(ex, td, None)? {
        ex.tick(&mut ticks)?;
        let values = std::mem::take(&mut cursor.long_values);
        layout.place(stored_row(&ex.se().env, &toast::columns_as_written(&columns, &values), &row)?.0);
        rows.insert(rowid, ClusteredRow { version, values, row });
    }
    let found = (rows.len(), layout.pages());
    let slots: Vec<u64> = rows.keys().copied().collect();
    let btree = td.index(index).filter(|i| i.method == IndexMethod::Btree);
    let order = match point_gist_order(ex, td, index, &rows)? {
        Some(order) => order,
        None if cluster_sorts(&ex.cx.se, btree.is_some()) => {
            // PG `plan_cluster_use_sort`: with index scans disabled the sequential scan and sort wins, so
            // the rows keep the order a sort of the heap order gives (ties included).
            let idx = btree.ok_or_else(|| PgError::internal("CLUSTER sort without a btree index"))?;
            sorted_order(ex, idx, &rows)?
        }
        None => {
            let interval = match btree {
                Some(idx) => index_key::interval_for_bounds(&ex.cx.se.env, idx.oid, &idx.key_cols, &[], None, None)?,
                None => None,
            };
            let (Some(idx), Some(interval)) = (btree, interval) else {
                rowstore::renumber_rows(ex, td.oid, None)?;
                return Ok(found);
            };
            btree_order(ex, idx, &interval)?
        }
    };
    let mut moved = false;
    let mut taken = slots.iter();
    let mut writes = Vec::new();
    for from in order {
        // An entry without a row is stale.
        let Some(row) = rows.get(&from) else { continue };
        let Some(&to) = taken.next() else { break };
        moved |= from != to;
        writes.push((to, row));
    }
    if taken.next().is_some() {
        return Err(PgError::internal(format!("index {index} does not cover every row of relation {}", td.oid)));
    }
    rowstore::start_storage(ex, td.oid)?;
    for (to, r) in writes {
        ex.tick(&mut ticks)?;
        rowstore::move_row(ex, td, to, r.version, &r.values, &r.row)?;
    }
    if moved {
        index_maint::rebuild_unchecked(ex, td)?;
    }
    Ok(found)
}

/// Row ids in the key order of the btree index `idx`.
/// Whether CLUSTER sorts the heap instead of walking a btree index: the planner's choice when index scans
/// are off (PG `plan_cluster_use_sort`: the index path then carries `disable_cost` and loses).
fn cluster_sorts(se: &crate::context::SessionEnv<'_>, btree: bool) -> bool {
    let index_scans = se.guc.get("enable_indexscan").is_none_or(|v| matches!(v.to_ascii_lowercase().as_str(), "on" | "true" | "yes" | "1"));
    btree && !index_scans
}

/// The rowids of a CLUSTER sort: the rows in heap order, sorted by their btree key (the key without the
/// rowid suffix), with the quicksort of PG's tuplesort, so equal keys keep the order that sort leaves them in.
fn sorted_order(ex: &mut Executor, idx: &tabledesc::IndexDesc, rows: &BTreeMap<u64, ClusteredRow>) -> Result<Vec<u64>> {
    let mut keyed: Vec<(Vec<u8>, u64)> = Vec::with_capacity(rows.len());
    let mut ticks = 0u32;
    for (&rowid, r) in rows {
        ex.tick(&mut ticks)?;
        let key = match index_key::make_entry(ex, idx, rowid, &r.row)? {
            Some(entry) if entry.probe.is_none() => entry.key[..entry.key.len().saturating_sub(8)].to_vec(),
            Some(entry) => entry.key,
            None => Vec::new(),
        };
        keyed.push((key, rowid));
    }
    crate::sortutil::tuple_sort(&mut keyed, &mut |a, b| Ok(a.0.cmp(&b.0)))?;
    Ok(keyed.into_iter().map(|(_, rowid)| rowid).collect())
}

fn btree_order(ex: &mut Executor, idx: &tabledesc::IndexDesc, interval: &index_key::KeyInterval) -> Result<Vec<u64>> {
    let mut order = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    if idx.is_compared() {
        order.extend(compared::search(ex, idx, &compared::Bounds::default())?.iter().map(|e| e.rowid));
    }
    while !idx.is_compared() {
        ex.check_interrupts()?;
        let lower = match &after {
            Some(key) => Bound::Excluded(key.as_slice()),
            None => interval.start.as_ref().map(Vec::as_slice),
        };
        let kv: &dyn pgarbor_common::KvRead = &*ex.txn();
        let batch = kv_scan_vec(kv, lower, interval.end.as_ref().map(Vec::as_slice), INDEX_BATCH)?;
        for (_, value) in &batch {
            order.push(index_key::rowid_of_entry_value(value)?);
        }
        match batch.into_iter().last() {
            Some((key, _)) => after = Some(key),
            None => break,
        }
    }
    Ok(order)
}

/// The order of a GiST index over `point` keys, built from the rows already there: PostgreSQL sorts them
/// along a Z-order curve (`gist_point_sortsupport`), NULL keys last. `None` for any other index.
fn point_gist_order(
    ex: &mut Executor,
    td: &tabledesc::TableDesc,
    index: Oid,
    rows: &BTreeMap<u64, ClusteredRow>,
) -> Result<Option<Vec<u64>>> {
    let Some(idx) = td.index(index).filter(|i| i.method == IndexMethod::Gist) else { return Ok(None) };
    if idx.keys.iter().any(|k| k.ty.oid != pgarbor_types::oids::POINT) {
        return Ok(None);
    }
    let mut keyed = Vec::with_capacity(rows.len());
    let mut points: BTreeMap<u64, (f64, f64)> = BTreeMap::new();
    for (&rowid, ClusteredRow { row, .. }) in rows {
        ex.check_interrupts()?;
        let mut key = Vec::with_capacity(idx.keys.len());
        for k in &idx.keys {
            let value = match (&k.expr, k.column) {
                (Some(expr), _) => crate::eval::eval(ex, expr, row)?,
                (None, Some(attnum)) => usize::try_from(attnum - 1)
                    .ok()
                    .and_then(|i| row.get(i))
                    .cloned()
                    .ok_or_else(|| PgError::internal("index key column out of range"))?,
                (None, None) => return Err(PgError::internal("index key without a column or expression")),
            };
            // (is NULL, z-order): NULL sorts after every point.
            key.push(match &value {
                Datum::Geo(g) => match g.as_ref() {
                    Geo::Point(p) => {
                        points.insert(rowid, (p.x, p.y));
                        (false, gist_order::z_order(p.x, p.y))
                    }
                    _ => return Err(PgError::internal("point index key of another geometric type")),
                },
                _ => (true, 0),
            });
        }
        keyed.push((key, rowid));
    }
    keyed.sort();
    let sorted: Vec<u64> = keyed.into_iter().map(|(_, rowid)| rowid).collect();
    // How PostgreSQL cuts pages is known for an index of the point alone that it builds by sorting.
    let buffered = ex.se().env.snapshot().index(index).is_some_and(|i| i.options.iter().any(|o| o.eq_ignore_ascii_case("buffering=on")));
    if idx.keys.len() > 1 || !idx.include.is_empty() || buffered {
        return Ok(Some(sorted));
    }
    let keys: Vec<Option<(f64, f64)>> = sorted.iter().map(|rowid| points.get(rowid).copied()).collect();
    let order = gist_order::scan_order(&keys, &mut || ex.check_interrupts())?;
    Ok(Some(order.into_iter().filter_map(|i| sorted.get(i).copied()).collect()))
}

/// The relations `CLUSTER table` rewrites: the table, or the partitions of a partitioned table.
fn storage_members(snap: &CatalogSnapshot, table: Oid) -> Vec<Oid> {
    let stores = |oid: &Oid| match snap.relation(*oid) {
        Some(r) => r.kind == RelKind::Table || r.view.as_ref().is_some_and(|v| r.kind == RelKind::MatView && v.populated),
        None => false,
    };
    let partitioned = snap.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable);
    let members = if partitioned { snap.inheritance_tree(table) } else { vec![table] };
    members.into_iter().filter(stores).collect()
}

/// PG `get_tables_to_cluster`: the tables with a clustered index that the role may MAINTAIN.
fn clustered_tables(cx: &mut ExecContext, snap: &CatalogSnapshot) -> Result<Vec<Oid>> {
    let mut found: Vec<(Oid, Oid)> = snap
        .user_relations()
        .filter_map(|r| Some((snap.indexes_of(r.oid).iter().find(|i| i.clustered)?.oid, r.oid)))
        .collect();
    found.sort_unstable();
    let mut out = Vec::with_capacity(found.len());
    for (_, table) in found {
        if may_cluster(cx, snap, table)? {
            out.extend(storage_members(snap, table));
        }
    }
    Ok(out)
}

/// PG `cluster_is_permitted_for_relation`: whether the role may MAINTAIN `table`, with a WARNING that it is skipped
/// if not.
fn may_cluster(cx: &mut ExecContext, snap: &CatalogSnapshot, table: Oid) -> Result<bool> {
    match perm::require_relation_privilege(&cx.se, table, acl_mode::MAINTAIN, &[]) {
        Ok(()) => Ok(true),
        Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => {
            let name = snap.relation(table).map(|r| r.name.as_str()).unwrap_or_default();
            let message = format!("permission denied to cluster \"{name}\", skipping it");
            cx.notice(PgError::new(SqlState::WARNING, message).with_severity(Severity::Warning));
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Index entries read per batch by CLUSTER.
const INDEX_BATCH: usize = 1024;

/// `pg_checkpoint` predefined role (builtin oid 4544, catalog `builtin::objects`).
const PG_CHECKPOINT_ROLE: Oid = 4544;

/// `pg_maintain` predefined role (builtin oid 6337).
pub(crate) const PG_MAINTAIN_ROLE: Oid = 6337;

/// utility.c `CHECKPOINT`: only superusers and roles with the privileges of `pg_checkpoint` may run it.
fn require_checkpoint_privilege(cx: &ExecContext) -> Result<()> {
    let user = cx.se.env.current_user();
    let graph = pgarbor_catalog::acl::RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?;
    if graph.has_privs_of_role(user, PG_CHECKPOINT_ROLE)? {
        return Ok(());
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to execute CHECKPOINT command")
        .with_detail("Only roles with privileges of the \"pg_checkpoint\" role may execute this command."))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use pgarbor_catalog::session::SettingRow;
    use pgarbor_types::context::IoConfig;

    use super::*;
    use crate::context::{EngineServices, GucAccess, NoGuc, SessionEnv};
    use crate::memtxn::MemTxn;

    struct CpGuc(Option<&'static str>);

    impl GucAccess for CpGuc {
        fn get(&self, name: &str) -> Option<String> {
            if name.eq_ignore_ascii_case("log_checkpoints") {
                self.0.map(str::to_string)
            } else {
                None
            }
        }
        fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
            NoGuc.set(name, value, is_local)
        }
        fn check_setting(&self, name: &str, value: &str) -> Result<()> {
            NoGuc.check_setting(name, value)
        }
        fn check_reset(&self, name: &str) -> Result<()> {
            NoGuc.check_reset(name)
        }
        fn check_parameter_name(&self, name: &str) -> Result<()> {
            NoGuc.check_parameter_name(name)
        }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            NoGuc.settings()
        }
    }

    struct LogCapture(Rc<RefCell<Vec<String>>>);

    impl EngineServices for LogCapture {
        fn server_log(&self, message: &str) {
            self.0.borrow_mut().push(message.to_string());
        }
    }

    fn run_checkpoint(setting: Option<&'static str>) -> Vec<String> {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let guc = CpGuc(setting);
        let logs = Rc::new(RefCell::new(Vec::new()));
        let services = LogCapture(Rc::clone(&logs));
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let res = exec_maintenance(&mut cx, MaintenanceKind::Checkpoint, &[], None).unwrap();
        assert_eq!(res.tag(), "CHECKPOINT");
        logs.borrow().clone()
    }

    #[test]
    fn log_checkpoints_silent_when_unset_or_off() {
        assert!(run_checkpoint(None).is_empty());
        assert!(run_checkpoint(Some("off")).is_empty());
    }

    #[test]
    fn log_checkpoints_emits_start_and_complete_when_on() {
        let logs = run_checkpoint(Some("on"));
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0], "LOG:  checkpoint starting: immediate force wait");
        assert!(logs[1].starts_with(
            "LOG:  checkpoint complete: wrote 0 buffers (0.0%), wrote 0 SLRU buffers; 0 WAL file(s) added, 0 removed, 0 recycled; write="
        ));
        assert!(logs[1].ends_with(
            "sync files=0, longest=0.000 s, average=0.000 s; distance=0 kB, estimate=0 kB; lsn=0/00000000, redo lsn=0/00000000"
        ));
    }
}
