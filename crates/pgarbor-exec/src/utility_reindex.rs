//! `REINDEX` planning, execution (regular, concurrent, partitioned, tablespace), and rewrite helpers.
use pgarbor_catalog::builtin;
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_catalog::partition;
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::{LockMode as CoreLockMode, WaitPolicy};

use crate::analyze::sizes::{self, Origin};
use crate::concurrent_index;
use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::error;
use crate::index_maint;
use crate::result::ExecResult;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc;

/// One table to rebuild: its OID, name and the index OIDs to rebuild on it.
pub(super) struct ReindexItem {
    pub(super) table: Oid,
    name: String,
    pub(super) indexes: Vec<Oid>,
}

/// Position of `table` in `items`, appending an empty item when it is not there yet.
fn item_position(items: &mut Vec<ReindexItem>, table: Oid, name: &str) -> usize {
    if let Some(pos) = items.iter().position(|i| i.table == table) {
        return pos;
    }
    items.push(ReindexItem { table, name: name.to_string(), indexes: Vec::new() });
    items.len() - 1
}

/// REINDEX of a partitioned table or index cannot run inside a transaction block or a function,
/// because PostgreSQL rebuilds each partition in its own transaction (`ReindexPartitions`).
/// `refusal` is the forbidding rule of the caller's context; its error gets PostgreSQL's context.
pub fn check_partitioned_reindex(
    snap: &CatalogSnapshot,
    targets: &[Oid],
    refusal: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let partitioned = |table: Oid| snap.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable);
    let found = targets.iter().find_map(|&oid| match snap.class(oid) {
        Some(ClassRef::Relation(rel)) if partitioned(rel) => Some((oid, "table", "REINDEX TABLE")),
        Some(ClassRef::Index(idx)) if snap.index(idx).is_some_and(|i| partitioned(i.table)) => {
            Some((oid, "index", "REINDEX INDEX"))
        }
        _ => None,
    });
    let Some((oid, what, command)) = found else { return Ok(()) };
    refusal(command).map_err(|error| {
        let Some((namespace, name, _)) = snap.class_identity(oid) else { return error };
        let schema = snap.namespace(namespace).map(|n| n.name.as_str()).unwrap_or_default();
        error.with_context_line(format!("while reindexing partitioned {what} \"{schema}.{name}\""))
    })
}

/// Queue the partition indexes below `table` (only those under `parent_index` when it is given).
/// Partitioned tables and indexes have no storage, so only the leaves are rebuilt.
pub(super) fn partition_items(
    snap: &CatalogSnapshot,
    table: Oid,
    parent_index: Option<Oid>,
    items: &mut Vec<ReindexItem>,
) -> Result<()> {
    for (child, _) in partition::partitions_of(snap, table)? {
        let rel = snap.relation(child).ok_or_else(|| error::relation_vanished(child))?;
        let indexes: Vec<Oid> = snap
            .indexes_of(child)
            .into_iter()
            .filter(|i| parent_index.is_none_or(|p| i.parent == p))
            .map(|i| i.oid)
            .collect();
        match rel.kind {
            RelKind::Table => {
                let pos = item_position(items, child, &rel.name);
                for index in indexes {
                    if !items[pos].indexes.contains(&index) {
                        items[pos].indexes.push(index);
                    }
                }
            }
            RelKind::PartitionedTable if parent_index.is_none() => partition_items(snap, child, None, items)?,
            RelKind::PartitionedTable => {
                for index in indexes {
                    partition_items(snap, child, Some(index), items)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The indexes that REINDEX INDEX of `index` rebuilds: those of the partitions, or the index itself.
pub(crate) fn rebuilt_for_index(snap: &CatalogSnapshot, index: Oid) -> Result<Vec<Oid>> {
    let items = reindex_plan(snap, &[index])?;
    Ok(items.into_iter().flat_map(|item| item.indexes).collect())
}

/// Resolve the REINDEX targets against the catalog snapshot into owned work items (no borrow of the
/// snapshot survives the call). Empty `targets` = every user table, in OID order.
fn reindex_plan(snap: &CatalogSnapshot, targets: &[Oid]) -> Result<Vec<ReindexItem>> {
    let mut items: Vec<ReindexItem> = Vec::new();
    if targets.is_empty() {
        let mut tables: Vec<(Oid, String)> = snap
            .user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
            .map(|r| (r.oid, r.name.clone()))
            .collect();
        tables.sort();
        for (oid, name) in tables {
            let pos = item_position(&mut items, oid, &name);
            for idx in snap.indexes_of(oid) {
                if !items[pos].indexes.contains(&idx.oid) {
                    items[pos].indexes.push(idx.oid);
                }
            }
        }
        return Ok(items);
    }
    // Long values are stored with their row: a TOAST index has nothing to rebuild.
    let toast = |table: Oid| snap.relation(table).is_some_and(|r| r.kind == RelKind::Toast);
    for &oid in targets {
        match snap.class(oid) {
            None => return Err(error::relation_vanished(oid)),
            Some(ClassRef::Relation(table)) if toast(table) => {}
            Some(ClassRef::Index(index)) if snap.index(index).is_some_and(|i| toast(i.table)) => {}
            Some(ClassRef::Relation(rel_oid)) => {
                let rel = snap.relation(rel_oid).ok_or_else(|| error::relation_vanished(rel_oid))?;
                if rel.kind == RelKind::PartitionedTable {
                    partition_items(snap, rel_oid, None, &mut items)?;
                    continue;
                }
                if !matches!(rel.kind, RelKind::Table | RelKind::MatView) {
                    return Err(PgError::new(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("\"{}\" is not a table or materialized view", rel.name),
                    ));
                }
                let pos = item_position(&mut items, rel_oid, &rel.name);
                for idx in snap.indexes_of(rel_oid) {
                    if !items[pos].indexes.contains(&idx.oid) {
                        items[pos].indexes.push(idx.oid);
                    }
                }
            }
            Some(ClassRef::Index(idx_oid)) => {
                let idx = snap.index(idx_oid).ok_or_else(|| error::relation_vanished(idx_oid))?;
                let table = snap.relation(idx.table).ok_or_else(|| error::relation_vanished(idx.table))?;
                if table.kind == RelKind::PartitionedTable {
                    partition_items(snap, table.oid, Some(idx_oid), &mut items)?;
                    continue;
                }
                let pos = item_position(&mut items, table.oid, &table.name);
                if !items[pos].indexes.contains(&idx_oid) {
                    items[pos].indexes.push(idx_oid);
                }
            }
            Some(ClassRef::Sequence(seq_oid)) => {
                let name = snap.class_identity(seq_oid).map(|c| c.1.to_string()).unwrap_or_default();
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("\"{name}\" is not a table or materialized view"),
                ));
            }
            Some(ClassRef::SystemIndex(_)) => {
                // System catalog indexes are virtual/in-memory in PGArbor; REINDEX is a safe no-op
                // after `require_maintenance_rights` and `check_system_targets` have validated it.
            }
        }
    }
    Ok(items)
}

/// REINDEX: per item take ShareLock on the table (PG `reindex_relation`), then for each index
/// delete its entry data and rebuild it from the heap. `multiple`: REINDEX SCHEMA, DATABASE or SYSTEM.
pub(super) fn reindex(
    cx: &mut ExecContext,
    targets: &[Oid],
    concurrently: bool,
    multiple: bool,
    tablespace: Option<&str>,
) -> Result<ExecResult> {
    // PG `ExecReindex` looks the tablespace up and checks its CREATE right before it looks at the targets.
    let space = reindex_tablespace(cx, tablespace)?;
    if !multiple {
        check_system_targets(cx.se.env.snapshot(), targets, concurrently, tablespace.is_some())?;
    }
    let items = reindex_plan(cx.se.env.snapshot(), targets)?;
    // An index the command names is rebuilt alone, without that of the TOAST table.
    let whole = targets.iter().all(|target| cx.se.env.snapshot().index(*target).is_none());
    // The one table REINDEX TABLE names; it says when there was nothing to do.
    let named_table = targets.first().copied().filter(|_| !multiple);
    let mut catalog_warned = false;
    if concurrently {
        for &target in targets {
            reindex_toast(cx, target)?;
        }
    }
    for item in &items {
        cx.txn.check_interrupts()?;
        // A catalog table is skipped by a multi-table REINDEX CONCURRENTLY, with one warning (PG ReindexMultipleTables).
        if concurrently && multiple && item.table < builtin::FIRST_UNPINNED_OID {
            if !catalog_warned {
                let warning = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot reindex system catalogs concurrently, skipping all");
                cx.notice(warning.with_severity(Severity::Warning));
                catalog_warned = true;
            }
            continue;
        }
        // A multi-table REINDEX passes over the temporary tables of other sessions.
        if crate::temp::is_other_temp(&cx.se.env, item.table) {
            if multiple {
                continue;
            }
            crate::temp::check_not_other_temp(&cx.se.env, item.table, "reindex")?;
        }
        let temporary =
            cx.se.env.snapshot().relation(item.table).is_some_and(|r| r.persistence == Persistence::Temp);
        if concurrently && !temporary {
            if !reindex_concurrently(cx, item, targets, space, whole)? && named_table == Some(item.table) {
                nothing_to_reindex(cx, item, "that can be reindexed concurrently")?;
            }
            continue;
        }
        lock_for_reindex(cx, item)?;
        // PG `reindex_index`: an index that a query of this session has open is not rebuilt under it.
        for &index in &item.indexes {
            crate::after::check_not_in_use(cx, cx.se.env.snapshot(), index, "REINDEX INDEX")?;
        }
        // The new sizes are recorded in the catalog: take its lock before the first write.
        cx.txn.lock_ddl()?;
        // An index left invalid (failed CREATE INDEX CONCURRENTLY) becomes valid by rebuilding.
        let invalid = |index: &Oid| cx.se.env.snapshot().index(*index).is_some_and(|i| !i.valid);
        for index in item.indexes.iter().copied().filter(invalid).collect::<Vec<_>>() {
            crate::ddl_driver::run_ddl(cx, |ddl| ddl.set_index_valid(index, true))?;
        }
        let built = build_indexes(cx, item.table, &item.indexes, true)?;
        sizes::record_builds(cx, item.table, &built, Origin::Rebuilt)?;
        new_filenodes(cx, item.indexes.clone())?;
        if whole {
            run_ddl(cx, |ddl| ddl.rebuilt_toast_index(item.table, false))?;
        }
        move_indexes(cx, &item.indexes, space)?;
        if built.is_empty() && named_table == Some(item.table) {
            nothing_to_reindex(cx, item, "to reindex")?;
        }
    }
    Ok(ExecResult::command("REINDEX"))
}

/// The tablespace of `REINDEX (TABLESPACE name)`.
pub(super) fn reindex_tablespace(cx: &mut ExecContext, name: Option<&str>) -> Result<Option<Oid>> {
    let Some(name) = name else { return Ok(None) };
    Ok(Some(crate::ddl_driver::run_ddl(cx, |ddl| ddl.target_tablespace(name))?.0))
}

/// What REINDEX refuses to do to a system catalog, a TOAST table or an index of either that it names
/// (PG `ReindexRelationConcurrently`, `reindex_index`).
fn check_system_targets(snap: &CatalogSnapshot, targets: &[Oid], concurrently: bool, moves: bool) -> Result<()> {
    let refused = |message: String| Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
    for &target in targets {
        let table = match snap.class(target) {
            Some(ClassRef::Index(_)) => snap.index(target).map_or(target, |i| i.table),
            Some(ClassRef::SystemIndex(_)) => builtin::system_rel(target).and_then(builtin::table_of_index).unwrap_or(target),
            _ => target,
        };
        let catalog = table < builtin::FIRST_UNPINNED_OID;
        if concurrently && catalog {
            return refused("cannot reindex system catalogs concurrently".into());
        }
        if moves && (catalog || snap.relation(table).is_some_and(|r| r.kind == RelKind::Toast)) {
            // A concurrent rebuild looks at the table first, the other one at each index.
            let toast_index = || snap.indexes_of(table).first().map(|i| i.oid);
            let index = builtin::first_index_of(target).or_else(toast_index).unwrap_or(target);
            let named = if concurrently || target != table { target } else { index };
            let name = snap.class_identity(named).map(|c| c.1).unwrap_or_default();
            return refused(format!("cannot move system relation \"{name}\""));
        }
    }
    Ok(())
}

fn move_indexes(cx: &mut ExecContext, indexes: &[Oid], space: Option<Oid>) -> Result<()> {
    let Some(space) = space else { return Ok(()) };
    crate::ddl_driver::run_ddl(cx, |ddl| indexes.iter().try_for_each(|index| ddl.set_relation_tablespace(*index, space)))
        .map(|_| ())
}

/// Record that the storage of each of `objects` was replaced.
pub(crate) fn new_filenodes(cx: &mut ExecContext, objects: Vec<Oid>) -> Result<()> {
    if objects.is_empty() {
        return Ok(());
    }
    let tables: Vec<Oid> = {
        let snap = cx.se.env.snapshot();
        objects.iter().copied().filter(|oid| snap.relation(*oid).is_some_and(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))).collect()
    };
    run_ddl(cx, move |d| objects.iter().try_for_each(|&oid| d.new_filenode(oid)))?;
    if tables.is_empty() {
        return Ok(());
    }
    // A table in new storage holds nothing older than the oldest transaction still running, which may
    // write to it (PG `heapam_relation_set_new_filelocator`).
    let xid = cx.txn.recent_xmin();
    let logical_tables = crate::ddl_repl::has_logical_slots_ctx(cx).then(|| tables.clone());
    run_ddl(cx, move |d| {
        tables.iter().try_for_each(|&oid| d.update_stats(oid, |s| (s.frozen_xid, s.freeze_limit) = (xid, xid)))
    })?;
    if let Some(logical_tables) = logical_tables {
        crate::ddl_repl::record_logical_truncate_if_empty(cx, &logical_tables);
    }
    Ok(())
}

/// The new file nodes of the TOAST table of `table` and its index, after VACUUM FULL rewrote them.
pub(crate) fn rewritten_toast(cx: &mut ExecContext, table: Oid) -> Result<()> {
    run_ddl(cx, move |d| d.rewritten_toast(table)).map(|_| ())
}

/// Fill the indexes of a table that CLUSTER or VACUUM FULL has rewritten. PG `reindex_relation` builds
/// every live index again from the rows, so index expressions run once per row, and an invalid index
/// becomes valid. An invalid unique or exclusion index is filled but stays invalid: the rewrite does not
/// check its constraint.
pub(crate) fn rebuild_after_rewrite(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let snapshot = cx.se.env.snapshot().clone();
    let (unchecked, built): (Vec<&pgarbor_catalog::model::Index>, Vec<_>) = snapshot
        .indexes_of(table)
        .iter()
        .filter(|i| i.is_live())
        .partition(|i| !i.valid && (i.unique || i.exclusion));
    // Marked first, so that the build sees them; an error takes the marks back with it.
    for oid in built.iter().filter(|i| !i.valid).map(|i| i.oid) {
        run_ddl(cx, |ddl| ddl.set_index_valid(oid, true))?;
    }
    let oids: Vec<Oid> = built.iter().map(|i| i.oid).collect();
    build_indexes(cx, table, &oids, false)?;
    if unchecked.is_empty() {
        return Ok(());
    }
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    for index in unchecked {
        let idx = tabledesc::any_index(ex.se(), index.oid)?;
        rowstore::delete_relation_data(&mut ex, index.oid)?;
        index_maint::refill_index(&mut ex, &td, &idx)?;
    }
    Ok(())
}

/// The new file nodes of a rewritten `table` and its indexes (CLUSTER, VACUUM FULL).
pub(crate) fn rewritten(cx: &mut ExecContext, table: Oid) -> Result<()> {
    let mut objects = vec![table];
    objects.extend(cx.se.env.snapshot().indexes_of(table).iter().map(|i| i.oid));
    new_filenodes(cx, objects)
}

/// The NOTICE of PG `ReindexTable`. A TOAST table has an index, so a table with one is never without.
fn nothing_to_reindex(cx: &mut ExecContext, item: &ReindexItem, what: &str) -> Result<()> {
    let td = tabledesc::build_table_desc(&cx.se, item.table)?;
    if !crate::relsize::has_toast_table(&cx.se, &td)? {
        cx.notice(PgError::notice(format!("table \"{}\" has no indexes {what}", item.name)));
    }
    Ok(())
}

/// REINDEX CONCURRENTLY of a TOAST table or its index that is not of a system catalog; nothing for any
/// other `target`.
fn reindex_toast(cx: &mut ExecContext, target: Oid) -> Result<()> {
    let snap = cx.se.env.snapshot().clone();
    let toast = snap.toast_indexes().find(|i| i.oid == target).map_or(target, |i| i.table);
    if !snap.relation(toast).is_some_and(|r| r.kind == RelKind::Toast) || toast < builtin::FIRST_UNPINNED_OID {
        return Ok(());
    }
    concurrent_index::lock_table(cx, toast)?;
    concurrent_index::refresh(cx)?;
    let Some(owner) = cx.se.env.snapshot().toast_owner(toast).map(|r| r.oid) else {
        return Err(error::relation_vanished(target));
    };
    concurrent_index::rebuild_toast(cx, owner, toast)
}

fn lock_for_reindex(cx: &mut ExecContext, item: &ReindexItem) -> Result<()> {
    if !cx.txn.lock_relation(item.table, CoreLockMode::Share, WaitPolicy::Block)? {
        return Err(error::relation_lock_not_available(&item.name));
    }
    // Readers of the table have its indexes locked until their transactions end.
    for index in &item.indexes {
        cx.txn.lock_more(*index, CoreLockMode::AccessExclusive)?;
    }
    cx.txn.ensure_rewrite_snapshot(&[item.table])
}

/// Fill `indexes` of `table` from its rows, in place of what they hold.
/// `check`: whether the constraints of the indexes are checked, as for REINDEX.
fn build_indexes(cx: &mut ExecContext, table: Oid, indexes: &[Oid], check: bool) -> Result<Vec<sizes::BuiltIndex>> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    for &index in indexes {
        let env = &ex.cx.se.env;
        let keys = env.snapshot().index(index).map_or(&[][..], |i| &i.keys);
        let stale = env.snapshot().index(index).is_some_and(|i| i.stale_keys(env).is_some());
        if stale || keys.iter().any(|k| k.collation != 0 && k.entry_collation == 0 && env.is_icu_collation(k.collation)) {
            crate::ddl_driver::run_ddl(ex.cx, |ddl| ddl.refresh_entry_order(index))?;
        }
    }
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    let mut built = Vec::with_capacity(indexes.len());
    for &index in indexes {
        let idx = td.index(index).ok_or_else(|| error::relation_vanished(index))?;
        rowstore::delete_relation_data(&mut ex, index)?;
        built.push(index_maint::build_checking(&mut ex, &td, idx, check)?);
    }
    Ok(built)
}

/// The indexes of `item` REINDEX CONCURRENTLY can rebuild; the others are skipped with a warning, unless
/// the command names them. `skip_dropped`: those that are gone are skipped too.
fn concurrent_indexes(cx: &mut ExecContext, item: &ReindexItem, targets: &[Oid], skip_dropped: bool) -> Result<Vec<Oid>> {
    let snap = cx.se.env.snapshot().clone();
    let mut kept = Vec::with_capacity(item.indexes.len());
    for &oid in &item.indexes {
        let index = match snap.index(oid) {
            Some(index) => index,
            None if skip_dropped => continue,
            None => return Err(error::relation_vanished(oid)),
        };
        let named = targets.contains(&oid);
        let schema = snap.namespace(index.namespace).map(|n| n.name.as_str()).unwrap_or_default();
        let warning = if !index.valid && !named {
            PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("skipping reindex of invalid index \"{schema}.{}\"", index.name),
            )
            .with_hint("Use DROP INDEX or REINDEX INDEX.")
        } else if index.exclusion && named {
            return Err(concurrent_index::exclusion_not_supported());
        } else if index.exclusion {
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot reindex exclusion constraint index \"{schema}.{}\" concurrently, skipping", index.name),
            )
        } else {
            kept.push(oid);
            continue;
        };
        cx.notice(warning.with_severity(Severity::Warning));
    }
    Ok(kept)
}

/// REINDEX CONCURRENTLY of one table: see `concurrent_index`. Returns whether there was an index to rebuild.
fn reindex_concurrently(
    cx: &mut ExecContext,
    item: &ReindexItem,
    targets: &[Oid],
    space: Option<Oid>,
    whole: bool,
) -> Result<bool> {
    // The table before this one is done with.
    let later = cx.stmt.ended_transaction;
    if later {
        concurrent_index::next_transaction(cx, true)?;
    }
    concurrent_index::lock_table(cx, item.table)?;
    if later {
        // Other sessions may have dropped the table or some of its indexes since the command was planned.
        concurrent_index::refresh(cx)?;
        if cx.se.env.snapshot().relation(item.table).is_none() {
            return Ok(true);
        }
    }
    let indexes = concurrent_indexes(cx, item, targets, later)?;
    if indexes.is_empty() {
        return Ok(false);
    }
    if space == Some(builtin::GLOBAL_TABLESPACE) {
        let e = "cannot move non-shared relation to tablespace \"pg_global\"";
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e));
    }
    concurrent_index::rebuild(cx, item.table, &indexes, space, whole)?;
    Ok(true)
}
