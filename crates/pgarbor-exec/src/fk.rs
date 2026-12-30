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
//!   Row locks: every referencing row is changed through `rowstore::lock_row` first (EvalPlanQual not
//!   needed: a concurrently deleted row is simply skipped).
//!
//! ## PERIOD
//! The last column of a temporal key is a range. The referenced rows with the same other columns must
//! together cover it, so a check collects and locks them all ([`referenced_periods`]). Only `NO ACTION`
//! exists: a referenced period may go or shrink where no referencing row needs it.
//!
//! ## Validation (`validate_foreign_key`, FollowUp::ValidateForeignKey)
//! Scan the whole FK table; for every row with a fully non-NULL key run the Child check; first failure
//! is returned (PG reports the same message/detail as an INSERT would).
#[path = "fk_check.rs"]
mod fk_check;
#[path = "fk_action.rs"]
mod fk_action;

pub(crate) use self::fk_action::lock_checked_table;
pub(crate) use self::fk_check::eq_under;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::{ConstraintKind, FkAction, RelKind, TriggerEvent};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_types::{Datum, TypeId};

use self::fk_action::{
    change_referencing, check_parent_gone, find_referencing, lock_checked_table_with_indexes, referenced_row_exists,
};
use self::fk_check::{
    cast_all, changed_through_casts, check_child_key, cols_changed, find_fk, index_order, missing_parent_error,
    mixed_nulls_error, needs_new_parent, needs_parent, parent_reference_error, pk_cols_changed, referenced_types,
    referencing_probe,
};
use crate::after::AfterEvent;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::Executor;
use crate::tabledesc::{leaf_partitions, table_desc, FkDesc, TableDesc};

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

fn set_col(row: &mut [Datum], attnum: i16, value: Datum) -> Result<()> {
    let slot = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| row.get_mut(i));
    match slot {
        Some(s) => {
            *s = value;
            Ok(())
        }
        None => Err(PgError::internal(format!("attribute {attnum} is outside the row"))),
    }
}

#[cfg(test)]
#[path = "fk_tests.rs"]
mod tests;
