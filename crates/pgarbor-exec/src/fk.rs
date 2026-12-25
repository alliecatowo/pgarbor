//! Foreign-key enforcement (lease EXE-32, sonnet): PostgreSQL's RI triggers
//! (`utils/adt/ri_triggers.c`) re-implemented as direct index probes.
//!
//! ## Events
//! A row change only queues events ([`queue_events`], called through `after::queue_row_events` when the
//! row and its index entries are written); `crate::after` fires them at the end of the query, or at
//! COMMIT for a deferred constraint. Referenced side first, then referencing side, by constraint OID.
//! * Referencing side ([`fire_check`]): queued when a row with a new key is stored. MATCH SIMPLE: any
//!   NULL skips the check; MATCH FULL: all NULL skips, a mix fails with 23503 DETAIL `MATCH FULL does not
//!   allow mixing of null and nonnull key values.`. The row is read again when the event fires: a row
//!   that is gone by then needs no parent, a row updated since is checked with its latest key. Looks up
//!   the referenced key in the unique index `fk.ref_index` (values cast to the referenced column types),
//!   locks that row `ForKeyShare` and requires its latest version to have the key (a concurrent
//!   committed DELETE of the parent is a violation).
//! * Referenced side ([`fire_action`]): queued when a row with a non-NULL key is deleted or its key
//!   changes. NULL keys are referenced by nothing.
//!
//! ## Actions on the referenced side
//! The referencing rows are found through an index of the FK table whose leading key columns are exactly
//! `fk.cols`, else by a scan comparing `fk.cols` with the old key cast to the FK column types.
//! * `NO ACTION`: nothing is wrong when some row has the old key again (`UPDATE p SET id = id + 1`) or no
//!   referencing row is left, else [`crate::error::fk_still_referenced`]. The only action that can be
//!   deferred.
//! * `RESTRICT`: the same without looking for a new row with the old key.
//! * `CASCADE` delete: every referencing row goes through `dml_delete::apply_delete`; `CASCADE` update:
//!   its FK columns get the new referenced values through `dml_inherit::update_or_move` (a row may change partitions). The events those
//!   changes cause join the queue being fired, so a chain of any length needs no recursion.
//! * `SET NULL` / `SET DEFAULT`: update the FK columns (`delete_set_columns` if non-empty for ON
//!   DELETE) of each referencing row to NULL / the column default; a NOT NULL FK column then fails with
//!   23502 as usual. `SET DEFAULT` runs the NO ACTION check afterwards (PG `ri_set`): if the default is
//!   still the vanished key, 23503 fires.
//! Row locks: every referencing row is changed through `rowstore::lock_row` first (EvalPlanQual not
//! needed: a concurrently deleted row is simply skipped).
//!
//! ## PERIOD
//! The last column of a temporal key is a range. The referenced rows with the same other columns must
//! together cover it, so a check collects and locks them all ([`referenced_periods`]). Only `NO ACTION`
//! exists: a referenced period may go or shrink where no referencing row needs it.
//!
//! ## Validation (`validate_foreign_key`, FollowUp::ValidateForeignKey)
//! Scan the whole FK table; for every row with a fully non-NULL key run the Child check; first failure
//! is returned (PG reports the same message/detail as an INSERT would).
use crate::fk_probe::{self, Probe};
use pgarbor_catalog::publication_dml::{check_replica_identity, RowChange};
use std::rc::Rc;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_catalog::model::{ConstraintKind, FkAction, FkMatch, IndexMethod, RelKind, StoredExpr, TriggerEvent};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_types::cast::{find_cast, CastContext, CastPathway};
use pgarbor_types::compare::{not_distinct, sql_eq};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec;
use pgarbor_types::range::period;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::record::values_image_eq;
use pgarbor_types::{Datum, TypeId};

use crate::after::AfterEvent;
use crate::dml_delete::apply_delete;
use crate::dml_inherit::update_or_move;
use crate::error::{fk_missing_parent, fk_still_referenced, key_description, row_lock_not_available};
use crate::eval::eval;
use crate::index_key::{entry_rowid, index_prefix};
use crate::index_maint;
use crate::rowstore::{self, HeapCursor, RowLock};
use crate::runtime::Executor;
use crate::tabledesc::{
    bind_column_default_text,
    bind_stored_text, columns_to_input_refs, leaf_partitions, move_referenced_side, table_desc, FkDesc, IndexDesc, TableDesc,
};

/// Queue the foreign-key events of one stored row change (module docs): `old` None = INSERT, `new`
/// None = DELETE.
pub fn queue_events(ex: &mut Executor, td: &TableDesc, rowid: u64, old: Option<&[Datum]>, new: Option<&[Datum]>) -> Result<()> {
    if let Some(old) = old {
        queue_referenced(ex, td, old, new)?;
    }
    let Some(new) = new else { return Ok(()) };
    for fk in &td.fks_out {
        if !triggers_fire(ex, fk.oid, td.oid, true) {
            continue;
        }
        // PG `RI_FKey_fk_upd_check_required`: only an UPDATE is looked at now. An INSERT queues the check for a NULL
        // key too, which then is a pending event and a call.
        if let Some(old) = old {
            if !needs_parent(&key_vals(new, &fk.cols)?, fk) {
                continue;
            }
            // The check of the INSERT does nothing for a row version that is no longer there, so this one must run also
            // if the key is the same.
            let ours = ex.rt.versions.ended_ours(td.oid, &*ex.cx.txn);
            if !ours {
                let changed = match changed_through_casts(ex, td, fk, old, new)? {
                    Some(changed) => changed,
                    None => needs_new_parent(&ex.cx.se.env, td, fk, old, new)?,
                };
                if !changed {
                    continue;
                }
            }
        }
        ex.cx.stmt.after.push(AfterEvent::FkCheck { fk: fk.oid, table: td.oid, rowid, update: old.is_some() });
    }
    Ok(())
}

/// The referenced-side events of one row change of `td`.
fn queue_referenced(ex: &mut Executor, td: &TableDesc, old: &[Datum], new: Option<&[Datum]>) -> Result<()> {
    for (i, fk) in td.fks_in.iter().enumerate() {
        // One event per constraint: firing it visits every referencing partition.
        if td.fks_in.iter().take(i).any(|f| f.oid == fk.oid) {
            continue;
        }
        if !triggers_fire(ex, fk.oid, td.oid, false) {
            continue;
        }
        let old_key = key_vals(old, &fk.ref_cols)?;
        if old_key.iter().any(Datum::is_null) {
            continue;
        }
        let new_key = match new {
            Some(new) if !pk_cols_changed(&fk.ref_cols, old, new)? => continue,
            Some(new) => Some(key_vals(new, &fk.ref_cols)?),
            None => None,
        };
        ex.cx.stmt.after.push(AfterEvent::FkAction { fk: fk.oid, table: td.oid, old_key, new_key });
    }
    Ok(())
}

/// An UPDATE moving a row between partitions deletes it from `source` and inserts it elsewhere, but
/// to the keys referencing the statement's table `td` it is one UPDATE (PG `ExecDelete` skips their
/// triggers). Drop the ON DELETE actions the delete queued since `start` for those keys;
/// [`queue_moved_actions`] queues the UPDATE. A key declared on `source` itself still sees a DELETE.
pub(crate) fn drop_moved_actions(ex: &mut Executor, td: Oid, source: Oid, start: usize) {
    let snap = ex.cx.se.env.snapshot().clone();
    let mut top = snap.partition_ancestors(td);
    top.push(td);
    for event in ex.cx.stmt.after.split_off(start) {
        match event {
            AfterEvent::FkAction { fk, table, new_key: None, .. }
                if table == source
                    && snap.constraint(fk).and_then(|c| c.fk.as_ref()).is_some_and(|f| top.contains(&f.ref_table)) => {}
            other => ex.cx.stmt.after.push(other),
        }
    }
}

/// Once the moved row is stored in `dest`: queue the ON UPDATE actions of the keys referencing the
/// statement's table `td` that changed (PG `ExecCrossPartitionUpdateForeignKey`, which refuses a key
/// declared between `source` and `td`). `td`'s triggers decide which fire, not those of the partitions.
pub(crate) fn queue_moved_actions(
    ex: &mut Executor,
    td: &TableDesc,
    source: &TableDesc,
    dest: &TableDesc,
    old: &[Datum],
    new: &[Datum],
) -> Result<()> {
    let snap = ex.cx.se.env.snapshot().clone();
    for ancestor in snap.partition_ancestors(source.oid) {
        if ancestor == td.oid {
            break;
        }
        let referenced = snap
            .foreign_keys_referencing(ancestor)
            .into_iter()
            .any(|c| c.kind == ConstraintKind::ForeignKey && c.enforced && !c.referenced_side);
        if referenced {
            let name = snap.relation(ancestor).map(|r| r.name.clone()).unwrap_or_default();
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot move tuple across partitions when a non-root ancestor of the source partition is directly referenced in a foreign key",
            )
            .with_detail(format!(
                "A foreign key points to ancestor \"{name}\" but not the root ancestor \"{}\".",
                td.name
            ))
            .with_hint(format!("Consider defining the foreign key on table \"{}\".", td.name)));
        }
    }
    for (i, fk) in td.fks_in.iter().enumerate() {
        let fk = fk.oid;
        if td.fks_in.iter().take(i).any(|f| f.oid == fk) || !triggers_fire(ex, fk, td.oid, false) {
            continue;
        }
        let columns = |table: &TableDesc| {
            let found = table.fks_in.iter().find(|f| f.oid == fk).map(|f| f.ref_cols.clone());
            found.ok_or_else(|| PgError::internal("foreign key is missing from the referenced partition"))
        };
        let from = columns(source)?;
        let old_key = key_vals(old, &from)?;
        if old_key.iter().any(Datum::is_null) {
            continue;
        }
        let new_key = key_vals(new, &columns(dest)?)?;
        // The partitions may order their columns differently: compare in the source's layout.
        let mut moved = old.to_vec();
        for (a, v) in from.iter().zip(&new_key) {
            set_col(&mut moved, *a, v.clone())?;
        }
        if cols_changed(&ex.cx.se.env, source, &from, old, &moved)? {
            // On the declared table, whose names PostgreSQL reports for the update.
            let declared = snap.constraint(fk).and_then(|c| c.fk.as_ref()).map(|f| f.ref_table);
            let table = declared.ok_or_else(|| PgError::internal("foreign key constraint is missing"))?;
            ex.cx.stmt.after.push(AfterEvent::FkAction { fk, table, old_key, new_key: Some(new_key) });
        }
    }
    Ok(())
}

/// Whether `ALTER TABLE .. DISABLE TRIGGER` or `session_replication_role` leaves the key's triggers
/// on `table`, which stores the changed row, switched on: those of the referencing (`check`) or the
/// referenced side. A partition has triggers of its own.
fn triggers_fire(ex: &Executor, fk: Oid, table: Oid, check: bool) -> bool {
    let replica = ex.cx.se.guc.get("session_replication_role").as_deref() == Some("replica");
    let Some(c) = ex.cx.se.env.snapshot().constraint(fk) else { return true };
    c.fk.as_ref().is_none_or(|f| {
        let (declared, mode, partitions) = if check {
            (c.table, f.check_triggers, &f.partition_check_triggers)
        } else {
            (f.ref_table, f.action_triggers, &f.partition_action_triggers)
        };
        if table == declared { mode } else { partitions.get(&table).copied().unwrap_or_default() }.fires(replica)
    })
}

/// Fire an [`AfterEvent::FkCheck`]: row `rowid` of the referencing table, if it still exists, must
/// have a parent.
pub fn fire_check(ex: &mut Executor, table: Oid, fk: Oid, rowid: u64) -> Result<()> {
    let (fk_td, fk) = find_fk(ex, table, fk)?;
    let Some(row) = rowstore::get_row(ex, &fk_td, rowid)? else { return Ok(()) };
    check_row(ex, &fk_td, &fk, &row, true)
}

/// The referencing row `row` satisfies `fk`. `per_row` is a trigger's check of one row, whose query
/// runs as the owner of the referenced table, unlike a query over the whole referencing table.
fn check_row(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, row: &[Datum], per_row: bool) -> Result<()> {
    let key = key_vals(row, &fk.cols)?;
    if !needs_parent(&key, fk) {
        return Ok(());
    }
    if key.iter().any(Datum::is_null) {
        return Err(mixed_nulls_error(fk));
    }
    let before = ex.cx.se.env.snapshot().clone();
    // PG `RI_Initial_Check` (`!per_row`) only takes AccessShareLock on the referenced table's indexes.
    if per_row {
        lock_checked_table(ex, fk.ref_table, LockMode::RowShare)?;
    } else {
        lock_checked_table_with_indexes(ex, fk.ref_table, LockMode::RowShare, LockMode::AccessShare)?;
    }
    if before.ptr_eq(ex.cx.se.env.snapshot()) {
        return check_child_key(ex, fk_td, fk, &key, per_row);
    }
    // The index that holds the key may have been replaced while the lock was waited for.
    let (fk_td, mut current) = find_fk(ex, fk_td.oid, fk.oid)?;
    current.name.clone_from(&fk.name);
    check_child_key(ex, &fk_td, &current, &key, per_row)
}

/// Fire an [`AfterEvent::FkAction`]: run the referential action of `fk` for a referenced key that was
/// deleted (`new_key` None) or updated to `new_key` (module docs).
pub fn fire_action(ex: &mut Executor, table: Oid, fk: Oid, old_key: &[Datum], new_key: Option<&[Datum]>) -> Result<()> {
    let leaves = lock_referencing(ex, fk, old_key, new_key.is_some())?;
    let ref_td = table_desc(&*ex.cx, table)?;
    let referencing: Vec<FkDesc> = ref_td.fks_in.iter().filter(|f| f.oid == fk).cloned().collect();
    // A referential action is not checked against the running statement's WITH CHECK OPTIONs.
    let outer_wco = std::mem::take(&mut ex.cx.stmt.wco);
    let outer_written = std::mem::take(&mut ex.cx.stmt.written);
    let result = crate::plpgsql::at_trigger_depth(|| {
        // PG runs the action as one statement on the table that declares the key, so that table's
        // statement triggers fire, whether or not a row matches.
        let statement = action_statement(ex, fk, new_key.is_some())?;
        if let Some((declared, event, updated)) = &statement {
            ex.rt.versions.next_command();
            ex.output_command()?;
            as_owner(ex, *declared, |ex| crate::triggers::before_statement_once(ex.cx, *declared, *event, updated))?;
        }
        for fk in referencing.iter().filter(|f| leaves.as_ref().is_none_or(|l| l.contains(&f.fk_table))) {
            let fk_td = table_desc(&*ex.cx, fk.fk_table)?;
            fire_action_on(ex, &fk_td, fk, old_key, new_key)?;
        }
        match &statement {
            Some((declared, event, updated)) => crate::triggers::queue_after_statement(ex.cx, *declared, *event, updated),
            None => Ok(()),
        }
    });
    ex.cx.stmt.wco = outer_wco;
    ex.cx.stmt.written = outer_written;
    result
}

/// The table locks of the query that the action of `fk` runs on the referencing table. For a partitioned one
/// they are returned: the partitions that can hold a row that references `old_key`.
fn lock_referencing(ex: &mut Executor, fk: Oid, old_key: &[Datum], update: bool) -> Result<Option<Vec<Oid>>> {
    let found = ex.cx.se.env.snapshot().constraint(fk).and_then(|c| c.fk.as_ref().map(|f| (c, f)));
    let (c, f) = found.ok_or_else(|| PgError::internal("foreign key constraint is missing"))?;
    let (table, ref_table) = (c.table, f.ref_table);
    // The last column of a temporal key is not compared for equality.
    let equal = c.columns.len().saturating_sub(usize::from(c.period));
    let cols: Vec<i16> = c.columns.iter().take(equal).copied().collect();
    let ref_cols: Vec<i16> = f.ref_columns.iter().take(equal).copied().collect();
    let mode = match if update { f.on_update } else { f.on_delete } {
        FkAction::NoAction | FkAction::Restrict => LockMode::RowShare,
        FkAction::Cascade | FkAction::SetNull | FkAction::SetDefault => LockMode::RowExclusive,
    };
    lock_checked_table(ex, table, mode)?;
    let td = table_desc(&*ex.cx, table)?;
    if td.kind != RelKind::PartitionedTable {
        return Ok(None);
    }
    // A key of another type would have to be converted first, so it excludes no partition here.
    let ref_td = table_desc(&*ex.cx, ref_table)?;
    let cols = if col_types(&td, &cols)? == col_types(&ref_td, &ref_cols)? { cols } else { Vec::new() };
    crate::partition::lock_for_key(ex, table, &cols, old_key, mode).map(Some)
}

/// Run `body` as the owner of `table`, as PG runs referential actions and index maintenance
/// (`brinsummarize` switches to the table owner's user id, so index expressions run as that user).
pub(crate) fn as_owner<T>(ex: &mut Executor, table: Oid, body: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let owner = ex
        .cx
        .se
        .env
        .snapshot()
        .relation(table)
        .ok_or_else(|| PgError::internal("referencing table not found"))?
        .owner;
    if owner == ex.cx.se.env.current_user() {
        return body(ex);
    }
    let rt = &mut *ex.rt;
    crate::plfunc::as_user(&mut *ex.cx, owner, |cx| body(&mut Executor::new(rt, cx)))
}

/// The table, kind and assigned columns of the statement a referential action runs; `None` for
/// `NO ACTION` and `RESTRICT`, which only read.
fn action_statement(ex: &Executor, fk: Oid, update: bool) -> Result<Option<(Oid, TriggerEvent, Vec<i16>)>> {
    let snap = ex.cx.se.env.snapshot();
    let found = snap.constraint(fk).and_then(|c| c.fk.as_ref().map(|f| (c, f)));
    let (c, f) = found.ok_or_else(|| PgError::internal("foreign key constraint is missing"))?;
    Ok(match if update { f.on_update } else { f.on_delete } {
        FkAction::NoAction | FkAction::Restrict => None,
        FkAction::Cascade if !update => Some((c.table, TriggerEvent::Delete, Vec::new())),
        FkAction::SetNull | FkAction::SetDefault if !update && !f.delete_set_columns.is_empty() => {
            Some((c.table, TriggerEvent::Update, f.delete_set_columns.clone()))
        }
        _ => Some((c.table, TriggerEvent::Update, c.columns.clone())),
    })
}

fn fire_action_on(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    old_key: &[Datum],
    new_key: Option<&[Datum]>,
) -> Result<()> {
    let action = if new_key.is_some() { fk.on_update } else { fk.on_delete };
    match action {
        FkAction::NoAction => check_parent_gone(ex, fk_td, fk, old_key),
        FkAction::Restrict => {
            let fk_types = col_types(fk_td, &fk.cols)?;
            let ref_types = referenced_types(ex, fk)?;
            let Some(probe) = referencing_probe(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
            if find_referencing(ex, fk_td, fk, &probe, 1, LockMode::RowShare)?.is_empty() {
                Ok(())
            } else {
                Err(parent_reference_error(ex, fk, old_key, &ref_types, action)?)
            }
        }
        FkAction::Cascade | FkAction::SetNull => change_referencing(ex, fk_td, fk, action, old_key, new_key),
        FkAction::SetDefault => {
            change_referencing(ex, fk_td, fk, action, old_key, new_key)?;
            check_parent_gone(ex, fk_td, fk, old_key)
        }
    }
}

/// Validate an existing foreign key against all rows of `table` (module docs).
pub fn validate_foreign_key(ex: &mut Executor, table: Oid, constraint: Oid) -> Result<()> {
    let fk_td = table_desc(&*ex.cx, table)?;
    if fk_td.kind == RelKind::PartitionedTable {
        // Each direct partition validates its own constraint, the one whose `conparentid` is this
        // constraint; a partitioned partition then passes the check down to its own partitions.
        let direct = pgarbor_catalog::partition::partitions_of(ex.cx.se.env.snapshot(), table)?;
        for (part, _) in direct {
            let own = ex
                .cx
                .se
                .env
                .snapshot()
                .constraints_of(part)
                .into_iter()
                .find(|c| c.parent == constraint)
                .map(|c| c.oid)
                .ok_or_else(|| PgError::internal(format!("foreign key {constraint} has no constraint in partition {part}")))?;
            validate_foreign_key(ex, part, own)?;
        }
        return Ok(());
    }
    // A table lists a key derived from a partitioned table's one under the oid of the key that
    // declares it; a violation still names the constraint being validated.
    let (declaring, name) = {
        let snap = ex.cx.se.env.snapshot();
        let mut found = snap.constraint(constraint);
        let name = found.map(|c| c.name.clone());
        while let Some(parent) = found.map(|c| c.parent).filter(|p| *p != 0) {
            found = snap.constraint(parent);
        }
        (found.map_or(constraint, |c| c.oid), name)
    };
    let mut fk = fk_td
        .fks_out
        .iter()
        .find(|f| f.oid == declaring)
        .cloned()
        .ok_or_else(|| PgError::internal(format!("foreign key {constraint} does not belong to relation {table}")))?;
    if let Some(name) = name {
        fk.name = name;
    }
    let per_row = !initial_check_possible(ex, &fk_td, &fk)?;
    let mut cursor = HeapCursor::new(fk_td.oid);
    while let Some((_rowid, row)) = cursor.next(ex, &fk_td, None)? {
        check_row(ex, &fk_td, &fk, &row, per_row)?;
    }
    Ok(())
}

/// Whether the current user can check every row of `fk_td` with one query (PG `RI_Initial_check`): it
/// reads the key columns of both tables and no row security hides rows of either. PostgreSQL otherwise
/// validates by firing the check trigger for each row.
fn initial_check_possible(ex: &Executor, fk_td: &TableDesc, fk: &FkDesc) -> Result<bool> {
    // No single query covers a temporal key.
    if fk.period {
        return Ok(false);
    }
    let env = &ex.cx.se.env;
    let user = env.current_user();
    for (table, columns) in [(fk_td.oid, &fk.cols), (fk.ref_table, &fk.ref_cols)] {
        if crate::perm::require_select(&ex.cx.se, table, columns, None).is_err() {
            return Ok(false);
        }
        let Some(rel) = env.snapshot().relation(table) else { continue };
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        if env.row_security_applies(rel, user)? && !graph.has_privs_of_role(user, rel.owner)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// After DETACH PARTITION: fail on a row of `table` whose key left with `departed` (PG
/// `RI_PartitionRemove_Check`). A row that already had no referenced row (the key is NOT VALID)
/// does not point into the departed partition and passes.
pub fn check_partition_removal(ex: &mut Executor, table: Oid, constraint: Oid, departed: Oid) -> Result<()> {
    let fk_td = table_desc(&*ex.cx, table)?;
    if fk_td.kind == RelKind::PartitionedTable {
        for leaf in leaf_partitions(ex.cx.se.env.snapshot(), table)? {
            check_partition_removal(ex, leaf, constraint, departed)?;
        }
        return Ok(());
    }
    let (fk_td, fk) = find_fk(ex, table, constraint)?;
    let departed_td = table_desc(&*ex.cx, departed)?;
    let holders = if departed_td.kind == RelKind::PartitionedTable {
        leaf_partitions(ex.cx.se.env.snapshot(), departed)?
    } else {
        vec![departed]
    };
    let mut cursor = HeapCursor::new(fk_td.oid);
    while let Some((_rowid, row)) = cursor.next(ex, &fk_td, None)? {
        // A NULL never matches a key of the departed partition.
        if key_vals(&row, &fk.cols)?.iter().any(Datum::is_null) {
            continue;
        }
        // A key on the departed table itself still finds its rows there, but a partitioned
        // referencing table may no longer use them (PG checks every partition's copy of the key).
        if fk.ref_table == departed {
            if holds_key(ex, &holders, &fk_td, &fk, &row)? {
                return Err(missing_parent_error(ex, &fk_td, &fk, &key_vals(&row, &fk.cols)?)?);
            }
            continue;
        }
        let Err(err) = check_row(ex, &fk_td, &fk, &row, false) else { continue };
        if err.sqlstate != SqlState::FOREIGN_KEY_VIOLATION || holds_key(ex, &holders, &fk_td, &fk, &row)? {
            return Err(err);
        }
    }
    Ok(())
}

/// One of the detached tables `holders` has the row that `row` references.
fn holds_key(ex: &mut Executor, holders: &[Oid], fk_td: &TableDesc, fk: &FkDesc, row: &[Datum]) -> Result<bool> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let ref_types = col_types(&ref_td, &fk.ref_cols)?;
    let key = key_vals(row, &fk.cols)?;
    let probe = as_owner(ex, fk.ref_table, |ex| cast_all(ex, &key, &fk_types, &ref_types))?;
    let names = col_names(&ref_td, &fk.ref_cols)?;
    for &holder in holders {
        let td = table_desc(&*ex.cx, holder)?;
        // The holder's columns and unique index no longer link to the referenced table's: match by name.
        let mut there = fk.clone();
        there.ref_cols = names
            .iter()
            .map(|n| td.cols.iter().find(|c| c.name == *n).map(|c| c.attnum))
            .collect::<Option<_>>()
            .ok_or_else(|| PgError::internal(format!("relation {holder} lacks a referenced column")))?;
        there.ref_index = td
            .indexes
            .iter()
            // A partial index has no entry for the rows outside its predicate.
            .find(|i| {
                i.unique && i.predicate.is_none() && i.keys.len() == there.ref_cols.len() && index_order(i, &there.ref_cols).is_ok()
            })
            .map(|i| i.oid)
            .ok_or_else(|| PgError::internal(format!("relation {holder} lacks the referenced unique index")))?;
        if referenced_row_exists(ex, &td, &there, &ref_types, &probe, false, true)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// After DETACH PARTITION, a referencing row that lost its parent pointed into the departed
/// partition: report it as PostgreSQL's removal check does. Other errors pass through.
pub fn partition_removal_error(mut err: PgError, partition: &str, name: &str, referencing: &str) -> PgError {
    if err.sqlstate != SqlState::FOREIGN_KEY_VIOLATION {
        return err;
    }
    let key = err.detail.as_deref().and_then(|d| d.rsplit_once(" is not present in table ")).map(|(k, _)| k);
    err.detail = key.map(|k| format!("{k} is still referenced from table \"{referencing}\"."));
    err.message = format!("removing partition \"{partition}\" violates foreign key constraint \"{name}\"");
    err.constraint = Some(name.to_string());
    err.table = Some(referencing.to_string());
    err
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

fn missing_col(td: &TableDesc, attnum: i16) -> PgError {
    PgError::internal(format!("attribute {attnum} of relation {} does not exist", td.oid))
}

fn col_type(td: &TableDesc, attnum: i16) -> Result<TypeId> {
    td.col(attnum).map(|c| c.ty).ok_or_else(|| missing_col(td, attnum))
}

fn col_types(td: &TableDesc, attnums: &[i16]) -> Result<Vec<TypeId>> {
    attnums.iter().map(|a| col_type(td, *a)).collect()
}

fn col_names(td: &TableDesc, attnums: &[i16]) -> Result<Vec<String>> {
    attnums.iter().map(|a| td.col(*a).map(|c| c.name.clone()).ok_or_else(|| missing_col(td, *a))).collect()
}

/// Value of attribute `attnum` (1-based) in a full table row.
fn col_val(row: &[Datum], attnum: i16) -> Result<Datum> {
    usize::try_from(attnum)
        .ok()
        .and_then(|a| a.checked_sub(1))
        .and_then(|i| row.get(i))
        .cloned()
        .ok_or_else(|| PgError::internal(format!("attribute {attnum} is outside the row")))
}

fn key_vals(row: &[Datum], attnums: &[i16]) -> Result<Vec<Datum>> {
    attnums.iter().map(|a| col_val(row, *a)).collect()
}

fn set_col(row: &mut Vec<Datum>, attnum: i16, value: Datum) -> Result<()> {
    let slot = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| row.get_mut(i));
    match slot {
        Some(s) => {
            *s = value;
            Ok(())
        }
        None => Err(PgError::internal(format!("attribute {attnum} is outside the row"))),
    }
}

/// True when some column in `attnums` differs (`IS DISTINCT FROM`) between the two row images.
fn cols_changed(env: &dyn TypeEnv, td: &TableDesc, attnums: &[i16], old: &[Datum], new: &[Datum]) -> Result<bool> {
    for a in attnums {
        let ty = col_type(td, *a)?;
        let o = col_val(old, *a)?;
        let n = col_val(new, *a)?;
        if !not_distinct(env, ty, &o, &n)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The referenced key changed (PG `ri_KeysEqual` on the PK side, `datum_image_eq`): a value that only
/// compares equal (`1.0` and `1.00`, `1 day` and `24 hours`) still counts as changed and propagates.
fn pk_cols_changed(attnums: &[i16], old: &[Datum], new: &[Datum]) -> Result<bool> {
    let key = |row: &[Datum]| attnums.iter().map(|a| col_val(row, *a)).collect::<Result<Vec<_>>>();
    Ok(!values_image_eq(&key(old)?, &key(new)?)?)
}

/// The new key of a referencing row is not implied by its old one (PG `ri_KeysEqual`): a period that only
/// shrinks is still covered.
fn needs_new_parent(env: &dyn TypeEnv, td: &TableDesc, fk: &FkDesc, old: &[Datum], new: &[Datum]) -> Result<bool> {
    let (Some((period, equal)), true) = (fk.cols.split_last(), fk.period) else {
        return cols_changed(env, td, &fk.cols, old, new);
    };
    let (was, is) = (col_val(old, *period)?, col_val(new, *period)?);
    Ok(cols_changed(env, td, equal, old, new)? || was.is_null() || is.is_null() || !period::contained_by(env, &is, &was)?)
}

/// `needs_new_parent` for a key with a column that a cast function takes to the type the constraint compares (PG
/// `ri_CompareWithCast`): the old and the new value are cast and compared, by a role that may execute the cast.
/// `None` for every other key.
fn changed_through_casts(ex: &mut Executor, td: &TableDesc, fk: &FkDesc, old: &[Datum], new: &[Datum]) -> Result<Option<bool>> {
    if fk.period {
        return Ok(None);
    }
    let fk_types = col_types(td, &fk.cols)?;
    let snapshot = ex.cx.se.env.snapshot();
    let Some(ops) = snapshot.constraint(fk.oid).and_then(|c| c.fk.as_ref()).map(|f| f.pf_eq_ops.clone()) else {
        return Ok(None);
    };
    let mut casts = Vec::with_capacity(fk_types.len());
    for (from, op) in fk_types.iter().zip(ops) {
        let to = ex.cx.se.env.operator_info(op).map(|op| op.right);
        casts.push(match to {
            Some(to) => match find_cast(&ex.cx.se.env, from.oid, to, CastContext::Implicit)? {
                Some(CastPathway::Func(function)) => Some((function, TypeId::of(to))),
                _ => None,
            },
            None => None,
        });
    }
    if casts.iter().all(Option::is_none) {
        return Ok(None);
    }
    // A key with a NULL is checked (or, MATCH FULL, refused) without calling anything.
    if key_vals(new, &fk.cols)?.iter().any(Datum::is_null) {
        return Ok(Some(true));
    }
    for ((attnum, from), cast) in fk.cols.iter().zip(&fk_types).zip(casts) {
        let (was, is) = (col_val(old, *attnum)?, col_val(new, *attnum)?);
        if was.is_null() {
            return Ok(Some(true));
        }
        let equal = match cast {
            Some((function, to)) => {
                match ex.cx.se.env.snapshot().function(function) {
                    Some(f) => crate::perm::require_function_privilege(&ex.cx.se, f)?,
                    None => crate::perm::require_builtin_privilege(&ex.cx.se, function)?,
                }
                let is = crate::eval_cast::cast_value(ex.cx, is, *from, to, CastContext::Implicit)?;
                let was = crate::eval_cast::cast_value(ex.cx, was, *from, to, CastContext::Implicit)?;
                !is.is_null() && not_distinct(&ex.cx.se.env, to, &was, &is)?
            }
            None => not_distinct(&ex.cx.se.env, *from, &was, &is)?,
        };
        if !equal {
            return Ok(Some(true));
        }
    }
    Ok(Some(false))
}

/// `key` matches the row's values of `attnums`: the last one overlaps, the others are equal. The row's
/// period, if so.
fn matching_period(
    env: &dyn TypeEnv,
    td: &TableDesc,
    row: &[Datum],
    attnums: &[i16],
    types: &[TypeId],
    key: &[Datum],
) -> Result<Option<Datum>> {
    let (Some((attnum, equal)), Some((_, types)), Some((period, key))) = (attnums.split_last(), types.split_last(), key.split_last())
    else {
        return Err(PgError::internal("foreign key without columns"));
    };
    let value = col_val(row, *attnum)?;
    let matches = key_matches(env, td, row, equal, types, key)? && !value.is_null() && period::overlap(env, &value, period)?;
    Ok(matches.then_some(value))
}

/// `key` (values of `attnums`) equals the values of this row of `td` under SQL `=` (NULL never matches), with
/// the collations of the columns: a key pair that differs in them has deterministic ones only.
fn key_matches(env: &dyn TypeEnv, td: &TableDesc, row: &[Datum], attnums: &[i16], types: &[TypeId], key: &[Datum]) -> Result<bool> {
    if attnums.len() != types.len() || attnums.len() != key.len() {
        return Err(PgError::internal("foreign key arity mismatch"));
    }
    for ((a, t), k) in attnums.iter().zip(types.iter()).zip(key.iter()) {
        let v = col_val(row, *a)?;
        let collation = td.cols.iter().find(|c| c.attnum == *a).map_or(0, |c| c.collation);
        if !eq_under(env, collation, *t, &v, k)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn eq_under(env: &dyn TypeEnv, collation: u32, ty: TypeId, a: &Datum, b: &Datum) -> Result<bool> {
    Ok(with_collation(env, collation, |env| sql_eq(env, ty, a, b))? == Some(true))
}

/// Whether this referencing row still refers to the probed key.
fn row_references(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, row: &[Datum], probe: &Probe) -> Result<bool> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let Some(cast_to) = &probe.cast_to else {
        return key_matches(&ex.cx.se.env, fk_td, row, &fk.cols, &fk_types, &probe.key);
    };
    let mut values = Vec::with_capacity(fk.cols.len());
    for a in &fk.cols {
        let collation = fk_td.cols.iter().find(|c| c.attnum == *a).map_or(0, |c| c.collation);
        values.push((col_val(row, *a)?, collation));
    }
    fk_probe::cast_column_matches(ex, &values, &fk_types, cast_to, &probe.key)
}

/// The probe for the rows that refer to `old_key`, or None when none can.
fn referencing_probe(ex: &mut Executor, fk: &FkDesc, old_key: &[Datum], ref_types: &[TypeId], fk_types: &[TypeId]) -> Result<Option<Probe>> {
    if fk_probe::needs_column_cast(&ex.cx.se.env, ref_types, fk_types) {
        return Ok(Some(Probe { key: old_key.to_vec(), cast_to: Some(ref_types.to_vec()) }));
    }
    Ok(referencing_key(ex, fk, old_key, ref_types, fk_types)?.map(|key| Probe { key, cast_to: None }))
}

/// Does a referencing row with this key take part in the constraint (module docs, MATCH rules)?
fn needs_parent(key: &[Datum], fk: &FkDesc) -> bool {
    match fk.match_type {
        FkMatch::Simple => !key.iter().any(Datum::is_null),
        FkMatch::Full | FkMatch::Partial => !key.iter().all(Datum::is_null),
    }
}

/// 23503 for a MATCH FULL key that is only partly NULL.
fn mixed_nulls_error(fk: &FkDesc) -> PgError {
    PgError::new(
        SqlState::FOREIGN_KEY_VIOLATION,
        format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", fk.fk_table_name, fk.name),
    )
    .with_detail("MATCH FULL does not allow mixing of null and nonnull key values.")
    .with_table(fk.fk_schema.as_str(), fk.fk_table_name.as_str())
    .with_constraint(fk.name.as_str())
}

/// The referenced key `old_key` in the referencing columns' types, or None when those types cannot
/// hold it, so that no row references it. PG compares through cross-type operators; an `int4` key
/// behind an `int2` column is found by its value, and one out of `int2` range matches nothing.
fn referencing_key(
    ex: &mut Executor,
    fk: &FkDesc,
    old_key: &[Datum],
    ref_types: &[TypeId],
    fk_types: &[TypeId],
) -> Result<Option<Vec<Datum>>> {
    let declared = declaring_table(ex, fk)?;
    as_owner(ex, declared, |ex| referencing_key_as_owner(ex, old_key, ref_types, fk_types))
}

/// The table that declares the foreign key. The query over the referencing table runs as its owner, so
/// does a cast it calls (18.7 CVE-2026-116303). The owner of a partition of that table has no say.
fn declaring_table(ex: &Executor, fk: &FkDesc) -> Result<Oid> {
    let declared = ex.cx.se.env.snapshot().constraint(fk.oid).map(|c| c.table);
    declared.ok_or_else(|| PgError::internal("foreign key constraint is missing"))
}

fn referencing_key_as_owner(ex: &mut Executor, old_key: &[Datum], ref_types: &[TypeId], fk_types: &[TypeId]) -> Result<Option<Vec<Datum>>> {
    let key = match cast_all(ex, old_key, ref_types, fk_types) {
        Ok(key) => key,
        Err(e) if e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE => return Ok(None),
        Err(e) => return Err(e),
    };
    // A conversion that rounds or truncates the value would find rows that reference another key.
    let back = cast_all(ex, &key, fk_types, ref_types)?;
    for ((b, old), ty) in back.iter().zip(old_key).zip(ref_types) {
        if !old.is_null() && sql_eq(&ex.cx.se.env, *ty, b, old)? != Some(true) {
            return Ok(None);
        }
    }
    Ok(Some(key))
}

/// Cast one value between two types (no-op when the type OIDs are equal).
fn cast_value(ex: &mut Executor, v: &Datum, from: TypeId, to: TypeId) -> Result<Datum> {
    if from.oid == to.oid || v.is_null() {
        return Ok(v.clone());
    }
    crate::eval_cast::cast_value(ex.cx, v.clone(), from, to, CastContext::Assignment)
}

fn cast_all(ex: &mut Executor, values: &[Datum], from: &[TypeId], to: &[TypeId]) -> Result<Vec<Datum>> {
    if values.len() != from.len() || values.len() != to.len() {
        return Err(PgError::internal("foreign key arity mismatch"));
    }
    let mut out = Vec::with_capacity(values.len());
    for ((v, f), t) in values.iter().zip(from.iter()).zip(to.iter()) {
        out.push(cast_value(ex, v, *f, *t)?);
    }
    Ok(out)
}

fn referenced_types(ex: &mut Executor, fk: &FkDesc) -> Result<Vec<TypeId>> {
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    col_types(&ref_td, &fk.ref_cols)
}

/// Position of each unique-index key column inside `attnums` (the FK's referenced columns), so that
/// a key given in `attnums` order can be probed in the index's own column order.
fn index_order(idx: &IndexDesc, attnums: &[i16]) -> Result<Vec<usize>> {
    if idx.keys.len() != attnums.len() {
        return Err(PgError::internal(format!("unique index {} does not match its foreign key", idx.oid)));
    }
    idx.keys
        .iter()
        .map(|k| -> Result<usize> {
            let col = k
                .column
                .ok_or_else(|| PgError::internal(format!("unique index {} has an expression key", idx.oid)))?;
            attnums
                .iter()
                .position(|a| *a == col)
                .ok_or_else(|| PgError::internal(format!("unique index {} does not match its foreign key", idx.oid)))
        })
        .collect()
}

fn reorder<T: Clone>(values: &[T], pos: &[usize]) -> Result<Vec<T>> {
    pos.iter()
        .map(|p| {
            values
                .get(*p)
                .cloned()
                .ok_or_else(|| PgError::internal("unique index column mapping is out of range"))
        })
        .collect()
}

/// The FK constraint `fk_oid` as it applies to rows of `table`, with that table's description.
fn find_fk(ex: &mut Executor, table: Oid, fk_oid: Oid) -> Result<(Rc<TableDesc>, FkDesc)> {
    let td = table_desc(&*ex.cx, table)?;
    let fk = td
        .fks_out
        .iter()
        .find(|f| f.oid == fk_oid)
        .cloned()
        .ok_or_else(|| PgError::internal(format!("foreign key {fk_oid} not found on relation {table}")))?;
    Ok((td, fk))
}

/// Stands for `Key (a)=(1)` when the current user may not read the key.
const HIDDEN_KEY: &str = "Key";

fn missing_parent_error(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, key: &[Datum]) -> Result<PgError> {
    let names = col_names(fk_td, &fk.cols)?;
    let types = col_types(fk_td, &fk.cols)?;
    let desc = match crate::visible::key(ex, fk_td.oid, fk.cols.iter().map(|c| Some(*c)))? {
        true => key_description(&ex.cx.se.io_ctx(), &names, &types, key)?,
        false => HIDDEN_KEY.to_string(),
    };
    Ok(fk_missing_parent(&fk.fk_schema, &fk.fk_table_name, &fk.name, &desc, &fk.ref_table_name))
}

fn still_referenced_error(ex: &mut Executor, fk: &FkDesc, ref_key: &[Datum], ref_types: &[TypeId]) -> Result<PgError> {
    parent_reference_error(ex, fk, ref_key, ref_types, FkAction::NoAction)
}

fn parent_reference_error(
    ex: &mut Executor,
    fk: &FkDesc,
    ref_key: &[Datum],
    ref_types: &[TypeId],
    action: FkAction,
) -> Result<PgError> {
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let names = col_names(&ref_td, &fk.ref_cols)?;
    let desc = match crate::visible::key(ex, fk.ref_table, fk.ref_cols.iter().map(|c| Some(*c)))? {
        true => key_description(&ex.cx.se.io_ctx(), &names, ref_types, ref_key)?,
        false => HIDDEN_KEY.to_string(),
    };
    Ok(parent_reference_diagnostic(fk, &desc, action))
}

fn parent_reference_diagnostic(fk: &FkDesc, desc: &str, action: FkAction) -> PgError {
    // PostgreSQL ri_triggers.c: ri_ReportViolation distinguishes RESTRICT from NO ACTION.
    if action == FkAction::Restrict {
        PgError::new(
            SqlState::RESTRICT_VIOLATION,
            format!(
                "update or delete on table \"{}\" violates RESTRICT setting of foreign key constraint \"{}\" on table \"{}\"",
                fk.ref_table_name, fk.name, fk.fk_table_name
            ),
        )
        .with_detail(format!("{desc} is referenced from table \"{}\".", fk.fk_table_name))
        .with_table(fk.fk_schema.as_str(), fk.fk_table_name.as_str())
        .with_constraint(fk.name.as_str())
    } else {
        fk_still_referenced(&fk.fk_schema, &fk.ref_table_name, &fk.name, &fk.fk_table_name, desc)
    }
}

// ---------------------------------------------------------------------------------------------
// Child side
// ---------------------------------------------------------------------------------------------

/// Verify that the referenced row for `key` (FK-column types) exists and is still live (module docs).
fn check_child_key(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, key: &[Datum], per_row: bool) -> Result<()> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let ref_types = col_types(&ref_td, &fk.ref_cols)?;
    // The query over the referenced table runs as its owner, so does a cast it calls (18.7 CVE-2026-116303).
    let cast = |ex: &mut Executor| cast_all(ex, key, &fk_types, &ref_types);
    let probe_ref = match if per_row { as_owner(ex, fk.ref_table, cast) } else { cast(ex) } {
        // PG compares across the integer types: a value the referenced type cannot hold equals no key.
        Err(e)
            if e.sqlstate == SqlState::NUMERIC_VALUE_OUT_OF_RANGE
                && !fk_probe::needs_column_cast(&ex.cx.se.env, &ref_types, &fk_types) =>
        {
            return Err(missing_parent_error(ex, fk_td, fk, key)?)
        }
        Ok(probe) => probe,
        Err(e) => return Err(e.with_context_line(check_query_sql(ex, &ref_td, fk, &ref_types, &fk_types)?)),
    };
    let present = if fk.period {
        // Under READ COMMITTED the check takes a new snapshot, as in `referenced_row_exists`.
        let latest = ex.txn().isolation().uses_statement_snapshot();
        let cover = referenced_periods(ex, fk, &ref_types, &probe_ref, latest)?;
        let period = probe_ref.last().ok_or_else(|| PgError::internal("foreign key without columns"))?;
        period::is_covered(&ex.cx.se.env, period, None, &cover)?
    } else {
        match find_referenced(ex, fk, &ref_td, &ref_types, &probe_ref, per_row) {
            Ok(present) => present,
            Err(e) => return Err(e.with_context_line(check_query_sql(ex, &ref_td, fk, &ref_types, &fk_types)?)),
        }
    };
    if present {
        Ok(())
    } else {
        Err(missing_parent_error(ex, fk_td, fk, key)?)
    }
}

/// Rowids of the rows of `td` that [`matching_period`] finds. A scan of the heap, like the check of the
/// key itself (`exclusion`).
fn overlapping_rowids(ex: &mut Executor, td: &TableDesc, attnums: &[i16], types: &[TypeId], key: &[Datum]) -> Result<Vec<u64>> {
    let mut cursor = HeapCursor::new(td.oid);
    let mut ticks = 0u32;
    let mut found = Vec::new();
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if matching_period(&ex.cx.se.env, td, &row, attnums, types, key)?.is_some() {
            found.push(rowid);
        }
    }
    Ok(found)
}

/// `SELECT ... FOR KEY SHARE` of one row by its id: the row, unless it is gone. With `latest` a transaction
/// snapshot does not matter: once the row's writers are done, its latest version counts. No lock is kept
/// then, as a transaction that takes the row away later checks against the rows this one has changed.
fn share_row(ex: &mut Executor, td: &TableDesc, rowid: u64, latest: bool) -> Result<Option<Vec<Datum>>> {
    if latest && !ex.txn().isolation().uses_statement_snapshot() {
        ex.txn().wait_for_key(&rowstore::row_key(td.oid, rowid), WaitPolicy::Block)?;
        return with_latest_read(ex, |ex| rowstore::get_row(ex, td, rowid));
    }
    let row = match rowstore::lock_row_for_select(ex, td, rowid, LockMode::ForKeyShare, WaitPolicy::Block)? {
        RowLock::Gone => return Ok(None),
        RowLock::NotAvailable => return Err(row_lock_not_available(&td.name)),
        RowLock::Current(row) | RowLock::Changed(row) => row,
    };
    rowstore::mark_locked(ex, td.oid, rowid, LockMode::ForKeyShare)?;
    Ok(Some(row))
}

/// Lock the referenced rows that have the leading columns of `key` and overlap its period, and return
/// their periods. `latest`: look at the latest committed rows, not the snapshot's.
fn referenced_periods(ex: &mut Executor, fk: &FkDesc, ref_types: &[TypeId], key: &[Datum], latest: bool) -> Result<Vec<Datum>> {
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let mut sides = Vec::new();
    if ref_td.kind == RelKind::PartitionedTable {
        // The period is the last column, and is not compared for equality.
        let scalar = key.get(..key.len().saturating_sub(1)).unwrap_or_default();
        let found = referenced_partitions(ex, fk, scalar)?;
        sides.extend(found.into_iter().map(|(td, on_leaf)| (td, on_leaf.ref_cols)));
    } else {
        sides.push((ref_td, fk.ref_cols.clone()));
    }
    let mut periods = Vec::new();
    ex.txn().next_command()?;
    for (td, cols) in &sides {
        let rowids = match latest {
            true => with_latest_read(ex, |ex| overlapping_rowids(ex, td, cols, ref_types, key))?,
            false => overlapping_rowids(ex, td, cols, ref_types, key)?,
        };
        for rowid in rowids {
            let Some(row) = share_row(ex, td, rowid, latest)? else { continue };
            periods.extend(matching_period(&ex.cx.se.env, td, &row, cols, ref_types, key)?);
        }
    }
    Ok(periods)
}

/// NO ACTION check for a referenced period that is gone or changed: what a referencing row shares with it
/// must still be covered by the rows that are left.
fn check_period_gone(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, old_key: &[Datum]) -> Result<()> {
    let ref_types = referenced_types(ex, fk)?;
    let cover = referenced_periods(ex, fk, &ref_types, old_key, true)?;
    let fk_types = col_types(fk_td, &fk.cols)?;
    let Some(fk_key) = referencing_key(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
    let uncovered = |ex: &Executor, row: &[Datum]| -> Result<bool> {
        let env = &ex.cx.se.env;
        match matching_period(env, fk_td, row, &fk.cols, &fk_types, &fk_key)? {
            Some(period) => Ok(!period::is_covered(env, &period, fk_key.last(), &cover)?),
            None => Ok(false),
        }
    };
    ex.txn().next_command()?;
    for rowid in with_latest_read(ex, |ex| overlapping_rowids(ex, fk_td, &fk.cols, &fk_types, &fk_key))? {
        let row = with_latest_read(ex, |ex| rowstore::get_row(ex, fk_td, rowid))?;
        let Some(row) = row else { continue };
        if !uncovered(ex, &row)? {
            continue;
        }
        // A writer that is about to delete or change the row decides first.
        let Some(row) = share_row(ex, fk_td, rowid, true)? else { continue };
        if uncovered(ex, &row)? {
            return Err(still_referenced_error(ex, fk, old_key, &ref_types)?);
        }
    }
    Ok(())
}

/// Find and lock the referenced row, in a partitioned table's partitions too.
fn find_referenced(
    ex: &mut Executor,
    fk: &FkDesc,
    ref_td: &TableDesc,
    ref_types: &[TypeId],
    probe_ref: &[Datum],
    per_row: bool,
) -> Result<bool> {
    Ok(if ref_td.kind == RelKind::PartitionedTable {
        let mut found = false;
        for (leaf_td, on_leaf) in referenced_partitions(ex, fk, probe_ref)? {
            if referenced_row_exists(ex, &leaf_td, &on_leaf, ref_types, probe_ref, true, per_row)? {
                found = true;
                break;
            }
        }
        found
    } else {
        referenced_row_exists(ex, ref_td, fk, ref_types, probe_ref, false, per_row)?
    })
}

/// An operand that is not of the operator's type is cast to it (PG `ri_GenerateQual`).
fn operand_cast(ex: &Executor, have: TypeId, want: Option<Oid>) -> Result<String> {
    let snapshot = ex.cx.se.env.snapshot();
    let Some(name) = want.filter(|t| *t != have.oid).and_then(|t| snapshot.type_name(t)) else { return Ok(String::new()) };
    Ok(format!("::pg_catalog.{}", pgarbor_types::text::format::quote_identifier(&name)?))
}

/// The CONTEXT of an error of the query PG `RI_FKey_check` looks for the referenced row with.
fn check_query_sql(ex: &Executor, ref_td: &TableDesc, fk: &FkDesc, ref_types: &[TypeId], fk_types: &[TypeId]) -> Result<String> {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let snapshot = ex.cx.se.env.snapshot();
    let operators = snapshot.constraint(fk.oid).and_then(|c| c.fk.as_ref()).map(|f| &f.pf_eq_ops);
    let cast = |have: TypeId, want: Option<Oid>| operand_cast(ex, have, want);
    let mut quals = Vec::new();
    for (i, attnum) in fk.ref_cols.iter().enumerate() {
        let column = ref_td.cols.iter().find(|c| c.attnum == *attnum);
        let name = &column.ok_or_else(|| PgError::internal("referenced column is missing from the table"))?.name;
        let operator = operators.and_then(|ops| ops.get(i)).and_then(|op| ex.cx.se.env.operator_info(*op));
        let sides = operator.map(|op| (op.left, op.right));
        let (Some(left), Some(right)) = (ref_types.get(i), fk_types.get(i)) else { continue };
        quals.push(format!(
            "{}{} OPERATOR(pg_catalog.=) ${}{}",
            q(name),
            cast(*left, sides.map(|s| s.0))?,
            i + 1,
            cast(*right, sides.map(|s| s.1))?,
        ));
    }
    let only = if ref_td.kind == RelKind::PartitionedTable { "" } else { "ONLY " };
    Ok(format!(
        "SQL statement \"SELECT 1 FROM {only}{}.{} x WHERE {} FOR KEY SHARE OF x\"",
        q(&ref_td.schema),
        q(&ref_td.name),
        quals.join(" AND ")
    ))
}

/// The table lock of a check's query, once for each statement: ROW SHARE for `SELECT ... FOR KEY SHARE`, ROW
/// EXCLUSIVE for an action that writes. What holders of conflicting locks committed counts from here on, so a
/// caller describes the table only after this.
pub(crate) fn lock_checked_table(ex: &mut Executor, relid: Oid, mode: LockMode) -> Result<()> {
    lock_checked_table_with_indexes(ex, relid, mode, mode)
}

fn lock_checked_table_with_indexes(
    ex: &mut Executor,
    relid: Oid,
    table_mode: LockMode,
    index_mode: LockMode,
) -> Result<()> {
    if ex.rt.checked_tables.contains(&(relid, table_mode)) && table_mode == index_mode {
        return Ok(());
    }
    // The check reads the latest rows, so waiting makes nothing stale.
    ex.txn().lock_more(relid, table_mode)?;
    let env = ex.cx.se.env.clone();
    for index in env.snapshot().indexes_of(relid) {
        ex.txn().lock_more(index.oid, index_mode)?;
    }
    crate::utility::follow_definitions(ex.cx)?;
    if table_mode == index_mode {
        ex.rt.checked_tables.push((relid, table_mode));
    }
    Ok(())
}

/// The partitions of the referenced table that can have `key`, the values of the leading columns of the
/// referenced key, each locked and then described, with `fk` as it applies to it.
fn referenced_partitions(ex: &mut Executor, fk: &FkDesc, key: &[Datum]) -> Result<Vec<(Rc<TableDesc>, FkDesc)>> {
    let cols = fk.ref_cols.get(..key.len()).ok_or_else(|| PgError::internal("foreign key without columns"))?;
    let held = crate::partition::lock_for_key(ex, fk.ref_table, cols, key, LockMode::RowShare)?;
    let mut sides = Vec::new();
    for leaf in leaf_partitions(ex.cx.se.env.snapshot(), fk.ref_table)? {
        if held.contains(&leaf) {
            let mut on_leaf = fk.clone();
            move_referenced_side(ex.cx.se.env.snapshot(), &mut on_leaf, leaf)?;
            sides.push((table_desc(&*ex.cx, leaf)?, on_leaf));
        }
    }
    Ok(sides)
}

/// Find and lock the row of `ref_td` holding the referenced key `probe_ref`.
fn referenced_row_exists(
    ex: &mut Executor,
    ref_td: &TableDesc,
    fk: &FkDesc,
    ref_types: &[TypeId],
    probe_ref: &[Datum],
    partitioned: bool,
    per_row: bool,
) -> Result<bool> {
    let idx = ref_td.index(fk.ref_index).ok_or_else(|| {
        PgError::internal(format!("unique index {} of relation {} does not exist", fk.ref_index, ref_td.oid))
    })?;
    if per_row {
        lock_checked_table(ex, ref_td.oid, LockMode::RowShare)?;
    } else {
        lock_checked_table_with_indexes(ex, ref_td.oid, LockMode::RowShare, LockMode::AccessShare)?;
    }
    let pos = index_order(idx, &fk.ref_cols)?;
    let probe = reorder(probe_ref, &pos)?;
    // Under READ COMMITTED PG's check takes a new snapshot, so a parent committed during the
    // statement counts. A transaction snapshot stays as it is.
    // It does so too for a partitioned referenced table, whatever the isolation level
    // (`RI_FKey_check` passes `detectNewRows`), to find the partitions' latest keys.
    let renews = ex.txn().isolation().uses_statement_snapshot();
    let found = if renews || partitioned {
        with_latest_read(ex, |ex| index_maint::lookup_unique(ex, idx, &probe))?
    } else {
        index_maint::lookup_unique(ex, idx, &probe)?
    };
    // PG looks the key up in the partition it routes to alone.
    if found.is_some() || !partitioned {
        crate::stat_counts::index_probe(ex, idx.oid, found.is_some());
    }
    // A row the transaction snapshot shows is locked like any other, so that a concurrent delete of
    // it waits, and one that committed since the snapshot is a serialization failure.
    let found = match partitioned && !renews {
        true => match index_maint::lookup_unique(ex, idx, &probe)? {
            None => found,
            visible => return lock_referenced(ex, ref_td, fk, ref_types, probe_ref, visible),
        },
        false => found,
    };
    if partitioned && !renews {
        let Some(rowid) = found else { return Ok(false) };
        let Some(img) = share_row(ex, ref_td, rowid, true)? else { return Ok(false) };
        return key_matches(&ex.cx.se.env, ref_td, &img, &fk.ref_cols, ref_types, probe_ref);
    }
    lock_referenced(ex, ref_td, fk, ref_types, probe_ref, found)
}

/// `SELECT ... FOR KEY SHARE` of the referenced row found, and whether it still has the key.
fn lock_referenced(
    ex: &mut Executor,
    ref_td: &TableDesc,
    fk: &FkDesc,
    ref_types: &[TypeId],
    probe_ref: &[Datum],
    found: Option<u64>,
) -> Result<bool> {
    Ok(match found {
        None => false,
        Some(rowid) => match rowstore::lock_row_for_select(ex, ref_td, rowid, LockMode::ForKeyShare, WaitPolicy::Block)
            .map_err(|e| rowstore::wait_context(ex, e, ref_td, rowid, "locking"))?
        {
            RowLock::Gone => {
                rowstore::check_not_moved(ex, ref_td.oid, rowid)?;
                false
            }
            RowLock::NotAvailable => return Err(row_lock_not_available(&ref_td.name)),
            RowLock::Current(img) | RowLock::Changed(img) => {
                // PG runs `SELECT ... FOR KEY SHARE` for every row it checks.
                ex.txn().next_command()?;
                rowstore::mark_locked(ex, ref_td.oid, rowid, LockMode::ForKeyShare)?;
                key_matches(&ex.cx.se.env, ref_td, &img, &fk.ref_cols, ref_types, probe_ref)?
            }
        },
    })
}

/// NO ACTION check for a vanished referenced key (module docs).
fn check_parent_gone(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, old_key: &[Datum]) -> Result<()> {
    if fk.period {
        return check_period_gone(ex, fk_td, fk, old_key);
    }
    // PG looks for the key and then for rows that refer to it with two `SELECT ... FOR KEY SHARE`.
    ex.txn().next_command()?;
    let ref_td = table_desc(&*ex.cx, fk.ref_table)?;
    let ref_types = col_types(&ref_td, &fk.ref_cols)?;
    // A partitioned referenced table (the target of a cross-partition UPDATE) stores its keys in
    // its leaves' partitions of the index.
    let mut sides = Vec::new();
    if ref_td.kind == RelKind::PartitionedTable {
        sides = referenced_partitions(ex, fk, old_key)?;
    } else {
        sides.push((ref_td, fk.clone()));
    }
    for (side_td, side) in &sides {
        let idx = side_td.index(side.ref_index).ok_or_else(|| {
            PgError::internal(format!("unique index {} of relation {} does not exist", side.ref_index, side_td.oid))
        })?;
        let probe = reorder(old_key, &index_order(idx, &side.ref_cols)?)?;
        lock_checked_table(ex, side_td.oid, LockMode::RowShare)?;
        let found = with_latest_read(ex, |ex| index_maint::lookup_unique(ex, idx, &probe))?.is_some();
        crate::stat_counts::index_probe(ex, idx.oid, found);
        if found {
            return Ok(());
        }
    }
    ex.txn().next_command()?;
    let fk_types = col_types(fk_td, &fk.cols)?;
    let Some(probe) = referencing_probe(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
    if find_referencing(ex, fk_td, fk, &probe, 1, LockMode::RowShare)?.is_empty() {
        return Ok(());
    }
    Err(still_referenced_error(ex, fk, old_key, &ref_types)?)
}

// ---------------------------------------------------------------------------------------------
// Referencing-row discovery
// ---------------------------------------------------------------------------------------------

/// An index of the FK table whose leading plain key columns are exactly `attnums` (partial indexes
/// are excluded: they do not contain every referencing row).
fn index_leads_with(idx: &IndexDesc, attnums: &[i16]) -> bool {
    idx.method == IndexMethod::Btree
        && !idx.is_compared()
        && idx.predicate.is_none()
        && idx.keys.len() >= attnums.len()
        && idx.key_cols.len() >= attnums.len()
        && idx.keys.iter().zip(attnums.iter()).all(|(k, a)| k.column == Some(*a) && k.expr.is_none())
}

/// Heap rowids of the index entries whose leading `n` key values equal `key`.
fn referencing_rowids(ex: &mut Executor, idx: &IndexDesc, n: usize, key: &[Datum]) -> Result<Vec<u64>> {
    let cols = idx
        .key_cols
        .get(..n)
        .ok_or_else(|| PgError::internal("index key description is shorter than the foreign key"))?;
    idx.check_usable()?;
    let mut prefix = index_prefix(idx.oid).to_vec();
    let enc = keycodec::encode_key_vec(&ex.cx.se.env, cols, key)?;
    prefix.extend_from_slice(&enc);
    let mut rowids = Vec::new();
    for item in ex.txn().scan_prefix(&prefix)? {
        let (k, v) = item?;
        rowids.push(entry_rowid(&k, &v)?);
    }
    Ok(rowids)
}

/// Run an RI query over the latest committed rows. PG runs them with a fresh snapshot even in a
/// REPEATABLE READ transaction (`ri_triggers.c`, `detectNewRows`): a referential action then fails
/// with 40001 when it locks a row the transaction snapshot lacks. `query` must not lock or write.
fn with_latest_read<T>(ex: &mut Executor, query: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let prior = ex.txn().begin_latest_read()?;
    let out = query(ex);
    if let Some(prior) = prior {
        ex.txn().end_latest_read(prior);
    }
    out
}

/// Rowids of the referencing rows whose FK columns equal `fk_key` (FK-column types), at most `limit`.
/// `mode` is the table lock of the query that looks for them.
fn find_referencing(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    probe: &Probe,
    limit: usize,
    mode: LockMode,
) -> Result<Vec<u64>> {
    lock_checked_table(ex, fk_td.oid, mode)?;
    // The scan runs as the owner of the declaring table too, so a cast the probe calls does (see `referencing_key`).
    let declared = declaring_table(ex, fk)?;
    as_owner(ex, declared, |ex| with_latest_read(ex, |ex| scan_referencing(ex, fk_td, fk, probe, limit)))
}

fn scan_referencing(ex: &mut Executor, fk_td: &TableDesc, fk: &FkDesc, probe: &Probe, limit: usize) -> Result<Vec<u64>> {
    let mut found: Vec<u64> = Vec::new();
    // A cast on the column keeps its index from being used.
    if let Some(idx) = fk_td.indexes.iter().find(|i| probe.cast_to.is_none() && index_leads_with(i, &fk.cols)) {
        let rowids = referencing_rowids(ex, idx, fk.cols.len(), &probe.key)?;
        let counter = crate::stat_counts::reads(ex, idx.oid);
        crate::stat_counts::add(&counter, |c| &c.scans);
        for rowid in rowids {
            if found.len() >= limit {
                break;
            }
            crate::stat_counts::add(&counter, |c| &c.returned);
            if let Some(row) = rowstore::get_row(ex, fk_td, rowid)? {
                crate::stat_counts::add(&counter, |c| &c.fetched);
                if row_references(ex, fk_td, fk, &row, probe)? {
                    found.push(rowid);
                }
            }
        }
    } else {
        let mut cursor = HeapCursor::new(fk_td.oid);
        let counter = crate::stat_counts::reads(ex, fk_td.oid);
        crate::stat_counts::add(&counter, |c| &c.scans);
        while found.len() < limit {
            let Some((rowid, row)) = cursor.next(ex, fk_td, None)? else {
                break;
            };
            crate::stat_counts::add(&counter, |c| &c.returned);
            if row_references(ex, fk_td, fk, &row, probe)? {
                found.push(rowid);
            }
        }
    }
    Ok(found)
}

/// Lock a referencing row and return its current image if it still references `fk_key`.
fn lock_matching(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    rowid: u64,
    mode: LockMode,
    probe: &Probe,
) -> Result<Option<Vec<Datum>>> {
    let img = match rowstore::lock_row(ex, fk_td, rowid, mode, WaitPolicy::Block)? {
        RowLock::Gone => return rowstore::check_not_moved(ex, fk_td.oid, rowid).map(|()| None),
        RowLock::NotAvailable => return Err(row_lock_not_available(&fk_td.name)),
        // The scan has matched this version: a cast function is not run for it again.
        RowLock::Current(img) if probe.cast_to.is_some() => return Ok(Some(img)),
        RowLock::Current(img) | RowLock::Changed(img) => img,
    };
    if row_references(ex, fk_td, fk, &img, probe)? {
        Ok(Some(img))
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------------
// Parent side
// ---------------------------------------------------------------------------------------------

/// SET DEFAULT's value for column `attnum` of the partition or table `fk_td`. It is the default of the
/// same-named column of `declared`, which PG's action statement targets: a partition's own default
/// does not apply (NULL when there is none).
fn column_default(ex: &mut Executor, declared: &TableDesc, fk_td: &TableDesc, attnum: i16) -> Result<Datum> {
    let missing = || PgError::internal("referential action column is missing from the table");
    let name = &fk_td.cols.iter().find(|c| c.attnum == attnum).ok_or_else(missing)?.name;
    let attnum = declared.cols.iter().find(|c| c.name == *name).ok_or_else(missing)?.attnum;
    let default: Option<(StoredExpr, String)> = ex
        .cx
        .se
        .env
        .snapshot()
        .relation(declared.oid)
        .and_then(|rel| rel.columns.iter().find(|c| c.attnum == attnum))
        .and_then(|c| c.default.as_ref().map(|d| (d.expr.clone(), c.name.clone())));
    let Some((stored, name)) = default else {
        return Ok(Datum::Null);
    };
    // Bound as an INSERT binds it: assignment-coerced to the column (or domain) type.
    let bound = bind_column_default_text(&ex.cx.se, &stored, declared.oid, &name, col_type(declared, attnum)?)?;
    let expr = columns_to_input_refs(bound)?;
    eval(ex, &expr, &[])
}

/// CASCADE / SET NULL / SET DEFAULT over every referencing row (module docs). PostgreSQL runs the
/// change as a statement of its own on the table that declares the key, as that table's owner
/// (`ri_PerformCheck`): an update through a partitioned table can move a row to another partition.
fn change_referencing(
    ex: &mut Executor,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    old_key: &[Datum],
    new_key: Option<&[Datum]>,
) -> Result<()> {
    let declared = ex.cx.se.env.snapshot().constraint(fk.oid).map(|c| c.table);
    let declared = table_desc(&*ex.cx, declared.ok_or_else(|| PgError::internal("foreign key constraint is missing"))?)?;
    let snapshot = ex.cx.se.env.snapshot();
    // Its BEFORE triggers may write the rows it is about to change.
    let has_triggers = snapshot
        .triggers_of(fk_td.oid)
        .any(|t| t.row && t.timing == pgarbor_catalog::model::TriggerTiming::Before);
    let view = if has_triggers { ex.cx.txn.open_read_view() } else { None };
    let caller_view = std::mem::replace(&mut ex.cx.stmt.view, view);
    let out = as_owner(ex, declared.oid, |ex| change_referencing_rows(ex, &declared, fk_td, fk, action, old_key, new_key));
    ex.cx.stmt.view = caller_view;
    out
}

#[allow(clippy::too_many_arguments)]
fn change_referencing_rows(
    ex: &mut Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    old_key: &[Datum],
    new_key: Option<&[Datum]>,
) -> Result<()> {
    let fk_types = col_types(fk_td, &fk.cols)?;
    let ref_types = referenced_types(ex, fk)?;
    let Some(probe) = referencing_probe(ex, fk, old_key, &ref_types, &fk_types)? else { return Ok(()) };
    let new_fk_vals: Option<Vec<Datum>> = match new_key {
        Some(nk) => {
            // ON UPDATE CASCADE assigns the new key: PG's UPDATE is refused when it is planned.
            if action == FkAction::Cascade {
                if let Some(err) = unassignable_key(ex, declared, fk_td, fk, &ref_types, &fk_types)? {
                    return Err(err);
                }
            }
            Some(cast_all(ex, nk, &ref_types, &fk_types)?)
        }
        None => None,
    };
    let set_cols: Vec<i16> = if new_key.is_none() && !fk.delete_set_columns.is_empty() {
        fk.delete_set_columns.clone()
    } else {
        fk.cols.clone()
    };
    // The action is a DELETE or UPDATE of the referencing table, which a publication may refuse before it looks for
    // a row (PG `CheckValidResultRel`).
    let change = match (action, new_key) {
        (FkAction::Cascade, None) => RowChange::Delete,
        _ => RowChange::Update,
    };
    if let Err(e) = check_replica_identity(ex.cx.se.env.snapshot(), fk_td.oid, change) {
        return Err(e.with_context_line(referencing_action_sql(ex, declared, fk_td, fk, action, &set_cols, new_key.is_some())?));
    }
    let mode = if new_key.is_some() { LockMode::ForNoKeyUpdate } else { LockMode::ForUpdate };
    for rowid in find_referencing(ex, fk_td, fk, &probe, usize::MAX, LockMode::RowExclusive)? {
        let new_vals = new_fk_vals.as_deref();
        if let Err(e) = change_referencing_row(ex, declared, fk_td, fk, action, rowid, mode, &probe, new_vals, &set_cols) {
            // PG runs these actions as SPI statements, so an error of the referencing row's constraints
            // or triggers is reported with the statement as its CONTEXT (`ri_triggers.c`).
            let sql = referencing_action_sql(ex, declared, fk_td, fk, action, &set_cols, new_vals.is_some())?;
            return Err(e.with_context_line(sql));
        }
    }
    Ok(())
}

/// PG's error for an action statement that assigns a key to a column with no cast from its type.
fn unassignable_key(
    ex: &Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    ref_types: &[TypeId],
    fk_types: &[TypeId],
) -> Result<Option<PgError>> {
    let env = &ex.cx.se.env;
    for ((a, from), to) in fk.cols.iter().zip(ref_types).zip(fk_types) {
        if find_cast(env, from.oid, to.oid, CastContext::Assignment)?.is_some() {
            continue;
        }
        let name = &fk_td.cols.iter().find(|c| c.attnum == *a).ok_or_else(|| missing_col(fk_td, *a))?.name;
        let type_name = |ty: &TypeId| pgarbor_types::names::format_type(env, ty.oid, -1);
        let sql = referencing_action_sql(ex, declared, fk_td, fk, FkAction::Cascade, &fk.cols, true)?;
        let query = sql.strip_prefix("SQL statement \"").and_then(|q| q.strip_suffix('"')).unwrap_or(&sql);
        let mut err = PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("column \"{name}\" is of type {} but expression is of type {}", type_name(to)?, type_name(from)?),
        )
        .with_hint("You will need to rewrite or cast the expression.");
        err.internal_query = Some(query.to_string());
        err.internal_position = query.find('$').and_then(|at| u32::try_from(query[..at].chars().count() + 1).ok());
        return Ok(Some(err));
    }
    Ok(None)
}

/// Apply the action to one referencing row, unless it stopped referencing the old key.
#[allow(clippy::too_many_arguments)]
fn change_referencing_row(
    ex: &mut Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    rowid: u64,
    mode: LockMode,
    probe: &Probe,
    new_fk_vals: Option<&[Datum]>,
    set_cols: &[i16],
) -> Result<()> {
    // Only the table's own BEFORE triggers, fired for an earlier row, can have written this one.
    // PostgreSQL notices while fetching the row for them and says "updated" for a DELETE as well.
    rowstore::check_not_self_modified(ex, fk_td.oid, rowid, "updated")?;
    let Some(img) = lock_matching(ex, fk_td, fk, rowid, mode, probe)? else { return Ok(()) };
    let mut row = img.clone();
    let changed = match (action, new_fk_vals) {
        (FkAction::Cascade, None) => {
            if apply_delete(ex, fk_td, rowid, &img, "deleted")? {
                let old = crate::partition::convert_row(fk_td, declared, &img);
                crate::triggers::record_change(ex.cx, declared, TriggerEvent::Delete, Some(&old), None);
            }
            return Ok(());
        }
        (FkAction::Cascade, Some(vals)) => {
            for (a, v) in fk.cols.iter().zip(vals.iter()) {
                set_col(&mut row, *a, v.clone())?;
            }
            fk.cols.as_slice()
        }
        (FkAction::SetNull | FkAction::SetDefault, _) => {
            for a in set_cols {
                let v = if action == FkAction::SetNull {
                    Datum::Null
                } else {
                    column_default(ex, declared, fk_td, *a)?
                };
                set_col(&mut row, *a, v)?;
            }
            set_cols
        }
        (FkAction::NoAction | FkAction::Restrict, _) => {
            return Err(PgError::internal("unexpected referential action in cascade"));
        }
    };
    if let Some((moved_to, stored)) = update_or_move(ex, declared, fk_td, rowid, &img, row, changed, changed)? {
        let old = crate::partition::convert_row(fk_td, declared, &img);
        let new = crate::partition::convert_row(moved_to.as_deref().unwrap_or(fk_td), declared, &stored);
        crate::triggers::record_change(ex.cx, declared, TriggerEvent::Update, Some(&old), Some(&new));
    }
    Ok(())
}

/// The statement PG's RI trigger runs on the referencing table: `UPDATE ONLY` for SET NULL /
/// SET DEFAULT / ON UPDATE CASCADE (`$1..$n` bind the new key for the update form), and the
/// quoting always double-quotes names as `ri_triggers.c` does.
fn referencing_action_sql(
    ex: &Executor,
    declared: &TableDesc,
    fk_td: &TableDesc,
    fk: &FkDesc,
    action: FkAction,
    set_cols: &[i16],
    cascade_update: bool,
) -> Result<String> {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    let col_name = |attnum: i16| -> Result<String> {
        fk_td
            .cols
            .iter()
            .find(|c| c.attnum == attnum)
            .map(|c| q(&c.name))
            .ok_or_else(|| PgError::internal("referential action column is missing from the table"))
    };
    let n = fk.cols.len();
    let mut sets: Vec<String> = Vec::new();
    let mut wheres: Vec<String> = Vec::new();
    let mut where_base = 0;
    match action {
        FkAction::Cascade if cascade_update => {
            for (i, a) in fk.cols.iter().enumerate() {
                sets.push(format!("{} = ${}", col_name(*a)?, i + 1));
            }
            where_base = n;
        }
        FkAction::SetNull | FkAction::SetDefault => {
            let value = if action == FkAction::SetNull { "NULL" } else { "DEFAULT" };
            for a in set_cols {
                sets.push(format!("{} = {value}", col_name(*a)?));
            }
        }
        _ => {}
    }
    let snapshot = ex.cx.se.env.snapshot();
    let operators = snapshot.constraint(fk.oid).and_then(|c| c.fk.as_ref()).map(|f| &f.pf_eq_ops);
    for (i, a) in fk.cols.iter().enumerate() {
        let operator = operators.and_then(|ops| ops.get(i)).and_then(|op| ex.cx.se.env.operator_info(*op));
        let have = fk_td.cols.iter().find(|c| c.attnum == *a).map(|c| c.ty);
        let cast = match have {
            Some(have) => operand_cast(ex, have, operator.map(|op| op.right))?,
            None => String::new(),
        };
        wheres.push(format!("${} OPERATOR(pg_catalog.=) {}{cast}", where_base + i + 1, col_name(*a)?));
    }
    let table = format!("{}.{}", q(&fk.fk_schema), q(&fk.fk_table_name));
    // `ri_triggers.c` leaves out ONLY for a partitioned referencing table.
    let only = if declared.kind == RelKind::PartitionedTable { "" } else { "ONLY " };
    let head = match action {
        FkAction::Cascade if !cascade_update => format!("DELETE FROM {only}{table}"),
        _ => format!("UPDATE {only}{table} SET {}", sets.join(", ")),
    };
    Ok(format!("SQL statement \"{head} WHERE {}\"", wheres.join(" AND ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tabledesc::IdxKeyDesc;

    fn fk_with(match_type: FkMatch, cols: Vec<i16>) -> FkDesc {
        FkDesc {
            oid: 1000,
            name: "c_a_fkey".to_string(),
            fk_table: 2000,
            fk_schema: "public".to_string(),
            fk_table_name: "c".to_string(),
            cols: cols.clone(),
            ref_table: 3000,
            ref_schema: "public".to_string(),
            ref_table_name: "p".to_string(),
            ref_cols: cols,
            ref_index: 4000,
            on_update: FkAction::NoAction,
            on_delete: FkAction::NoAction,
            match_type,
            deferrable: false,
            initially_deferred: false,
            validated: true,
            delete_set_columns: Vec::new(),
            period: false,
        }
    }

    #[test]
    fn restrict_and_no_action_have_distinct_parent_diagnostics() {
        let fk = fk_with(FkMatch::Simple, vec![1]);
        let restrict = parent_reference_diagnostic(&fk, "Key (a)=(1)", FkAction::Restrict);
        assert_eq!(restrict.sqlstate, SqlState::RESTRICT_VIOLATION);
        assert_eq!(restrict.message, "update or delete on table \"p\" violates RESTRICT setting of foreign key constraint \"c_a_fkey\" on table \"c\"");
        assert_eq!(restrict.detail.as_deref(), Some("Key (a)=(1) is referenced from table \"c\"."));
        assert_eq!(restrict.schema.as_deref(), Some("public"));
        assert_eq!(restrict.table.as_deref(), Some("c"));
        assert_eq!(restrict.constraint.as_deref(), Some("c_a_fkey"));
        assert_eq!(restrict.position, None);

        let no_action = parent_reference_diagnostic(&fk, "Key (a)=(1)", FkAction::NoAction);
        assert_eq!(no_action.sqlstate, SqlState::FOREIGN_KEY_VIOLATION);
        assert_eq!(no_action.message, "update or delete on table \"p\" violates foreign key constraint \"c_a_fkey\" on table \"c\"");
        assert_eq!(no_action.detail.as_deref(), Some("Key (a)=(1) is still referenced from table \"c\"."));
    }

    #[test]
    fn match_simple_skips_any_null_key() {
        let fk = fk_with(FkMatch::Simple, vec![1, 2]);
        assert!(!needs_parent(&[Datum::Int4(1), Datum::Null], &fk));
        assert!(needs_parent(&[Datum::Int4(1), Datum::Int4(2)], &fk));
    }

    #[test]
    fn match_full_skips_all_null_and_rejects_mixed() {
        let fk = fk_with(FkMatch::Full, vec![1, 2]);
        assert!(!needs_parent(&[Datum::Null, Datum::Null], &fk));
        assert!(needs_parent(&[Datum::Int4(1), Datum::Null], &fk));
        let err = mixed_nulls_error(&fk);
        assert!(err.sqlstate == SqlState::FOREIGN_KEY_VIOLATION);
        assert_eq!(err.detail.as_deref(), Some("MATCH FULL does not allow mixing of null and nonnull key values."));
    }

    #[test]
    fn index_order_maps_permuted_unique_index() {
        let key = |attnum: i16| IdxKeyDesc {
            column: Some(attnum),
            expr: None,
            ty: TypeId::of(23),
            descending: false,
            nulls_first: false,
            label: format!("c{attnum}"),
        };
        let idx = IndexDesc {
            valid: true,
            stale: None,
            exclusion: Vec::new(),
            without_overlaps: false,
            oid: 4000,
            name: "p_pkey".to_string(),
            unique: true,
            primary: true,
            deferrable: false,
            nulls_not_distinct: false,
            keys: vec![key(2), key(1)],
            include: Vec::new(),
            key_cols: Vec::new(),
            predicate: None,
            constraint: None,
            method: IndexMethod::Btree,
            checks: Vec::new(),
            rules: Vec::new(),
            key_options: Vec::new(),
            returned: Vec::new(),
            support: Vec::new(),
            options: Vec::new(),
        };
        assert_eq!(index_order(&idx, &[1, 2]).unwrap(), vec![1, 0]);
        assert!(index_order(&idx, &[1, 3]).is_err());
    }
}
