//! DROP, TRUNCATE, DROP OWNED, REASSIGN OWNED, DROP DATABASE (lease EXE-37). Catalog calls:
//! `pgarbor_catalog::ddl::drop_stmt` (`drop_by_names`), `ddl::comment` (`drop_owned`, `reassign_owned`).
//!
//! * [`exec_drop`]: ONE `run_ddl` with `ddl.drop_by_names(kind, &targets, if_exists, behavior)` where
//!   `behavior = DropBehavior::Cascade` if `cascade` else `Restrict`. The outcome's `DropRelationData`
//!   follow-ups remove the heap/index data (`rowstore::delete_relation_data`), `DropSequenceState` the
//!   sequence state. 2BP01 errors (`cannot drop table t because other objects depend on it`) and
//!   `drop cascades to ...` notices come from the catalog. Tag `DROP <KIND>` (`BoundStatement::tag()`).
//! * [`exec_truncate`] (`BoundTruncate{tables, restart_identity, cascade}`):
//!   1. require the `TRUNCATE` privilege on each table (`perm::require_relation_privilege`), lock every table `AccessExclusive`;
//!   2. refuse a table referenced by a foreign key from a table NOT in the list unless `cascade`:
//!      0A000 `cannot truncate a table referenced in a foreign key constraint` DETAIL `Table "c"
//!      references "p".` HINT `Truncate table "c" at the same time, or use TRUNCATE ... CASCADE.`;
//!      with `cascade` also truncate the referencing tables and emit NOTICE `truncate cascades to table
//!      "c"`;
//!   3. for each table delete all heap rows and all index entries (`delete_relation_data` of the table
//!      and of each of its indexes - transactional via the overlay, so ROLLBACK restores them);
//!   4. `restart_identity`: for each identity/serial sequence OWNED by the table's columns restart it at
//!      its start value (`seq_restart`) - via a `run_ddl` + `alter_sequence(RESTART)`, or directly
//!      through `ExecTxn::seq_restart` for owned sequences (ALTER SEQUENCE ... RESTART semantics).
//!   Tag `TRUNCATE TABLE`.
//! * [`exec_drop_owned`] / [`exec_reassign_owned`]: `drop_owned(roles, behavior)`, `reassign_owned(old,
//!   new)` (tags `DROP OWNED`, `REASSIGN OWNED`) followed by follow-ups.
//! * [`exec_drop_database`]: removes the `pg_database` row and the database's tree at commit.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::{Constraint, ConstraintKind, IndexMethod, RelKind};
use pgarbor_catalog::ddl::drop_stmt::DropKind;
use pgarbor_catalog::model::acl_mode;
use pgarbor_catalog::{CatalogSnapshot, DropBehavior};
use pgarbor_catalog::model::TriggerEvent;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::later::StorageChange;
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::{BoundDrop, BoundTruncate};

use crate::after::check_not_in_use;
use crate::context::ExecContext;
use crate::ddl_driver::{run_ddl, run_shared_ddl, stands_alone, with_parallel_ddl};
use crate::ddl_followup::run_followups;
use crate::error::{relation_lock_not_available, relation_vanished};
use crate::perm;
use crate::result::ExecResult;
use crate::rowstore::delete_relation_data;
use crate::runtime::{Executor, Runtime};

/// NOTICE 00000 (PG `ereport(NOTICE, ...)`).
fn notice(message: String) -> PgError {
    PgError::new(SqlState::SUCCESSFUL_COMPLETION, message).with_severity(Severity::Notice)
}

/// `DROP <KIND>` command tag (`BoundStatement::tag()` of a `BoundDrop`).
fn drop_tag(kind: DropKind) -> String {
    let word = match kind {
        DropKind::Table => "TABLE",
        DropKind::View => "VIEW",
        DropKind::MaterializedView => "MATERIALIZED VIEW",
        DropKind::Index => "INDEX",
        DropKind::Sequence => "SEQUENCE",
        DropKind::ForeignTable => "FOREIGN TABLE",
        DropKind::Type => "TYPE",
        DropKind::Domain => "DOMAIN",
        DropKind::Schema => "SCHEMA",
        DropKind::Function => "FUNCTION",
        DropKind::Procedure => "PROCEDURE",
        DropKind::Routine => "ROUTINE",
        DropKind::Aggregate => "AGGREGATE",
        DropKind::Role => "ROLE",
    };
    format!("DROP {word}")
}

fn behavior_of(cascade: bool) -> DropBehavior {
    if cascade {
        DropBehavior::Cascade
    } else {
        DropBehavior::Restrict
    }
}

/// Unqualified relation name, or XX000 `cache lookup failed for relation N` when the OID is unknown.
fn relation_name(snap: &CatalogSnapshot, oid: Oid) -> Result<String> {
    match snap.relation(oid) {
        Some(rel) => Ok(rel.name.clone()),
        None => Err(relation_vanished(oid)),
    }
}

/// 0A000 raised by PG `heap_truncate_check_FKs` when a referencing table is not truncated too.
fn truncate_fk_error(child: &str, parent: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot truncate a table referenced in a foreign key constraint")
        .with_detail(format!("Table \"{child}\" references \"{parent}\"."))
        .with_hint(format!("Truncate table \"{child}\" at the same time, or use TRUNCATE ... CASCADE."))
}

/// PG `heap_truncate_find_FKs` for one table: the tables whose foreign keys reference it, in OID
/// order. A key that references a partitioned table references each of its partitions, and a key of a
/// partitioned table is a key of each of its partitions.
fn referencing_tables(snap: &CatalogSnapshot, rel: Oid) -> Vec<Oid> {
    let mut found = std::collections::BTreeSet::new();
    for target in std::iter::once(rel).chain(snap.partition_ancestors(rel)) {
        for con in snap.foreign_keys_referencing(target) {
            let mut queue = vec![con.table];
            while let Some(table) = queue.pop() {
                found.insert(table);
                if snap.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
                    queue.extend(snap.inheritance_children(table));
                }
            }
        }
    }
    found.into_iter().collect()
}

/// PG `heap_truncate_check_FKs` looks only at tables with triggers and at partitioned ones: a NOT ENFORCED foreign
/// key makes no trigger, so alone it does not keep the referenced table from being truncated.
fn has_truncate_triggers(snap: &CatalogSnapshot, rel: Oid) -> bool {
    let enforced = |c: &Constraint| c.kind == ConstraintKind::ForeignKey && c.enforced;
    snap.relation(rel).is_none_or(|r| r.kind == RelKind::PartitionedTable || r.had_trigger)
        || snap.triggers_of(rel).next().is_some()
        // A deferrable key is checked by a trigger.
        || snap.constraints_of(rel).iter().any(|c| enforced(c) || c.deferrable && c.kind != ConstraintKind::ForeignKey)
        || snap.foreign_keys_referencing(rel).into_iter().any(enforced)
}

/// Non-CASCADE check: every table referencing one of `rels` must itself be in `rels`.
fn check_fk_restrict(snap: &CatalogSnapshot, rels: &[Oid]) -> Result<()> {
    for &parent in rels.iter().filter(|r| has_truncate_triggers(snap, **r)) {
        for child in referencing_tables(snap, parent) {
            if !rels.contains(&child) {
                let child = relation_name(snap, child)?;
                let parent_name = relation_name(snap, parent)?;
                return Err(truncate_fk_error(&child, &parent_name));
            }
        }
    }
    Ok(())
}

/// Lock one table for TRUNCATE (`AccessExclusive`, waiting for holders like PG's `table_open`).
fn lock_for_truncate(cx: &mut ExecContext, name: &str, oid: Oid) -> Result<()> {
    if !cx.txn.lock_relation(oid, LockMode::AccessExclusive, WaitPolicy::Block)? {
        return Err(relation_lock_not_available(name));
    }
    Ok(())
}

/// `TRUNCATE` privilege on one table for the current role (PG `truncate_check_perms`).
fn truncate_perm(cx: &ExecContext, oid: Oid) -> Result<()> {
    perm::require_relation_privilege(&cx.se, oid, acl_mode::TRUNCATE, &[])
}

pub fn exec_drop(cx: &mut ExecContext, d: &BoundDrop) -> Result<ExecResult> {
    let tag = drop_tag(d.kind);
    cx.txn.check_writable(&tag)?;
    let behavior = behavior_of(d.cascade);
    if d.concurrently {
        if let Some((table, index)) = concurrent_target(cx, d)? {
            crate::concurrent_index::drop_index(cx, table, index, d)?;
            return Ok(ExecResult::command(tag));
        }
    }
    let parallel = parallel_drop(cx, d)?;
    with_parallel_ddl(cx, parallel, |cx| drop_relations(cx, d, behavior, tag))
}

/// `DROP TABLE` and `DROP INDEX` without `CASCADE` run as parallel DDL if every target's table stands
/// alone: then the locks on the targets cover what the statement writes.
fn parallel_drop(cx: &ExecContext, d: &BoundDrop) -> Result<bool> {
    use pgarbor_catalog::ddl::drop_stmt::DropKind;
    if d.cascade || !matches!(d.kind, DropKind::Table | DropKind::Index) {
        return Ok(false);
    }
    for target in &d.targets {
        let env = &cx.se.env;
        let Some(class) = env.lookup_class(target.schema.as_deref(), &target.name)? else { continue };
        let oid = pgarbor_catalog::ddl::drop_stmt::check_drop_relation_kind(env.snapshot(), d.kind, class, &target.name)?;
        let table = env.snapshot().index(oid).map_or(oid, |i| i.table);
        if !stands_alone(cx, table)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn drop_relations(cx: &mut ExecContext, d: &BoundDrop, behavior: DropBehavior, tag: String) -> Result<ExecResult> {
    crate::rel_locks::lock_drop_targets(cx, d.kind, &d.targets)?;
    crate::rel_locks::lock_drop_plan(cx, d.kind, &d.targets, d.if_exists, behavior)?;
    let before = cx.se.env.clone();
    let (_, outcome) = run_ddl(cx, |ddl| ddl.drop_by_names(d.kind, &d.targets, d.if_exists, behavior))?;
    crate::rel_locks::lock_dropped(cx, before.snapshot(), &outcome.dropped)?;
    let temp = before.existing_temp_namespace();
    let was_temp = |oid| before.snapshot().relation(oid).is_some_and(|r| Some(r.namespace) == temp);
    if outcome.dropped.iter().any(|a| a.class == pgarbor_catalog::model::ObjClass::Relation && was_temp(a.oid)) {
        cx.txn.note_temp_drop();
    }
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    Ok(ExecResult::command(tag))
}

/// The table and index of a `DROP INDEX CONCURRENTLY` that has to wait for readers and writers. A
/// temporary index has none (PG `RemoveRelations`), and the ordinary path reports a missing name.
fn concurrent_target(cx: &ExecContext, d: &BoundDrop) -> Result<Option<(Oid, Oid)>> {
    let env = &cx.se.env;
    let Some(target) = d.targets.first() else { return Ok(None) };
    let Some(class) = env.lookup_class(target.schema.as_deref(), &target.name)? else { return Ok(None) };
    let snap = env.snapshot();
    let oid = pgarbor_catalog::ddl::drop_stmt::check_drop_relation_kind(snap, d.kind, class, &target.name)?;
    let Some(table) = snap.index(oid).map(|i| i.table) else { return Ok(None) };
    let temporary = snap.relation(table).is_some_and(|r| r.persistence == pgarbor_catalog::model::Persistence::Temp);
    Ok((!temporary).then_some((table, oid)))
}

/// Empties the heap and indexes of each of `rels`.
pub(crate) fn truncate_storage(cx: &mut ExecContext, snap: &CatalogSnapshot, rels: &[Oid]) -> Result<()> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut *cx);
    for &oid in rels {
        delete_relation_data(&mut ex, oid)?;
        ex.txn().note_storage_change(oid, StorageChange::Emptied);
        for idx in snap.indexes_of(oid) {
            // The table's lock came first, so nothing can have changed below it.
            ex.txn().lock_more(idx.oid, LockMode::AccessExclusive)?;
            delete_relation_data(&mut ex, idx.oid)?;
            ex.txn().pending_list(idx.oid, &mut |list| *list = Default::default());
            ex.txn().note_storage_change(idx.oid, StorageChange::Emptied);
            // An empty BRIN index still knows the size of its ranges.
            if idx.method == IndexMethod::Brin && idx.valid {
                let td = crate::tabledesc::build_table_desc(ex.se(), oid)?;
                if let Some(i) = td.index(idx.oid) {
                    crate::index_maint::build_index(&mut ex, &td, i)?;
                }
            }
        }
    }
    Ok(())
}

pub fn exec_truncate(cx: &mut ExecContext, t: &BoundTruncate) -> Result<ExecResult> {
    let mut parallel = !t.cascade;
    for &table in &t.tables {
        parallel = parallel && stands_alone(cx, table)?;
    }
    with_parallel_ddl(cx, parallel, |cx| truncate(cx, t))
}

fn truncate(cx: &mut ExecContext, t: &BoundTruncate) -> Result<ExecResult> {
    const TAG: &str = "TRUNCATE TABLE";
    cx.txn.check_writable(TAG)?;
    if t.tables.is_empty() {
        return Ok(ExecResult::command(TAG));
    }
    let env = cx.se.env.clone();
    let snap = env.snapshot();

    // 1. Explicit tables: resolve, lock AccessExclusive after checking the TRUNCATE privilege.
    let mut rels: Vec<Oid> = Vec::with_capacity(t.tables.len());
    for &oid in &t.tables {
        if rels.contains(&oid) {
            continue;
        }
        let name = relation_name(snap, oid)?;
        // PG `truncate_check_rel`: a foreign child or partition cannot be emptied without its wrapper, and the
        // statement keeps every row.
        if snap.relation(oid).is_some_and(|r| r.kind == pgarbor_catalog::RelKind::ForeignTable) {
            if pgarbor_catalog::ddl::foreign::table_handler(snap, oid).is_some() {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot truncate foreign table \"{name}\"")));
            }
            return Err(pgarbor_catalog::ddl::foreign::no_access(snap, oid));
        }
        // PG `RangeVarCallbackForTruncate`: a role that may not truncate does not wait for the lock.
        // Inheritance and partition descendants are not checked (PG `ExecuteTruncate`).
        if t.named.contains(&oid) {
            truncate_perm(cx, oid)?;
        }
        crate::temp::check_not_other_temp(&cx.se.env, oid, "truncate")?;
        lock_for_truncate(cx, &name, oid)?;
        check_not_in_use(cx, snap, oid, "TRUNCATE")?;
        rels.push(oid);
    }

    // 2. Foreign keys. CASCADE adds referencing tables round by round (PG `heap_truncate_find_FKs`),
    //    each with a NOTICE, a lock and a privilege check; RESTRICT refuses instead.
    if t.cascade {
        loop {
            let found: std::collections::BTreeSet<Oid> = rels
                .iter()
                .flat_map(|&parent| referencing_tables(snap, parent))
                .filter(|child| !rels.contains(child))
                .collect();
            if found.is_empty() {
                break;
            }
            for child in found {
                let name = relation_name(snap, child)?;
                lock_for_truncate(cx, &name, child)?;
                cx.notice(notice(format!("truncate cascades to table \"{name}\"")));
                truncate_perm(cx, child)?;
                check_not_in_use(cx, snap, child, "TRUNCATE")?;
                rels.push(child);
            }
        }
    } else {
        check_fk_restrict(snap, &rels)?;
    }

    // PG `ExecuteTruncateGuts`: each sequence that starts again is locked, so no other session draws from it.
    if t.restart_identity {
        for rel in rels.iter().filter_map(|&oid| snap.relation(oid)) {
            for col in &rel.columns {
                for seq in snap.sequences_owned_by(rel.oid, col.attnum) {
                    crate::rel_locks::lock_relation(cx, seq.oid, LockMode::AccessExclusive)?;
                }
            }
        }
    }

    // The new files are recorded in the catalog. Its lock is taken before anything is written, so that a
    // statement that finds the catalog changed can start again. Index entries and recorded sizes have to be
    // forgotten there; a table with neither is emptied beside another transaction's schema change, as
    // PostgreSQL does, and keeps its file node.
    let record_files = if crate::analyze::sizes::kept_for_truncate(cx, &rels)? {
        cx.txn.lock_ddl()?;
        true
    } else {
        cx.txn.lock_ddl_if_free()?
    };
    crate::analyze::sizes::before_truncate(cx, &rels)?;
    for &oid in &rels {
        crate::triggers::before_statement(cx, oid, TriggerEvent::Truncate, &[])?;
    }

    // 3. RESTART IDENTITY: every sequence owned by a column of a truncated table goes back to its
    //    START value (PG `ResetSequence`; `ExecTxn::seq_restart` sets the next nextval result).
    if t.restart_identity {
        for &oid in &rels {
            if let Some(rel) = snap.relation(oid) {
                for col in &rel.columns {
                    for seq in snap.sequences_owned_by(oid, col.attnum) {
                        cx.txn.seq_restart(seq.oid, seq.start)?;
                    }
                }
            }
        }
    }

    // 4. Delete every heap row and every index entry through the transaction view (ROLLBACK restores).
    truncate_storage(cx, snap, &rels)?;
    // PG `reindex_relation`, which gives every truncated table with storage new indexes, takes SHARE on it.
    for &oid in &rels {
        if snap.relation(oid).is_some_and(|r| matches!(r.kind, RelKind::Table)) {
            crate::rel_locks::lock_relation(cx, oid, LockMode::Share)?;
        }
    }
    // PG `ExecuteTruncateGuts` gives each truncated table and its indexes a new file (RelationSetNewRelfilenumber).
    let mut files = Vec::new();
    for &oid in &rels {
        files.push(oid);
        files.extend(snap.indexes_of(oid).iter().map(|i| i.oid));
    }
    if record_files {
        crate::utility::new_filenodes(cx, files)?;
    }
    for &oid in &rels {
        let (_, subxact) = cx.txn.writer_id();
        if let Some(stats) = cx.txn.stats() {
            stats.truncated(subxact, oid);
        }
        crate::triggers::queue_after_statement(cx, oid, TriggerEvent::Truncate, &[])?;
    }
    crate::after::finish_query(cx)?;
    Ok(ExecResult::command(TAG))
}

pub fn exec_drop_owned(cx: &mut ExecContext, roles: &[Oid], behavior: DropBehavior) -> Result<ExecResult> {
    cx.txn.check_writable("DROP OWNED")?;
    crate::rel_locks::lock_drop_owned_plan(cx, roles, behavior)?;
    let (_, outcome) = run_shared_ddl(cx, |ddl| ddl.drop_owned(roles, behavior))?;
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    Ok(ExecResult::command("DROP OWNED"))
}

pub fn exec_reassign_owned(cx: &mut ExecContext, old_roles: &[Oid], new_owner: Oid) -> Result<ExecResult> {
    cx.txn.check_writable("REASSIGN OWNED")?;
    let (_, outcome) = run_shared_ddl(cx, |ddl| ddl.reassign_owned(old_roles, new_owner))?;
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    Ok(ExecResult::command("REASSIGN OWNED"))
}

pub fn exec_drop_database(cx: &mut ExecContext, name: &str, if_exists: bool, force: bool) -> Result<ExecResult> {
    cx.txn.check_writable("DROP DATABASE")?;
    if cx.se.env.snapshot().database_by_name(name).is_none() {
        if if_exists {
            cx.notice(notice(format!("database \"{name}\" does not exist, skipping")));
            return Ok(ExecResult::command("DROP DATABASE"));
        }
        return Err(PgError::new(SqlState::INVALID_CATALOG_NAME, format!("database \"{name}\" does not exist")));
    }
    let mut dropped = None;
    let result = crate::ddl_objects::ddl_command(cx, "DROP DATABASE", |ddl| {
        dropped = ddl.drop_database(name)?;
        Ok(())
    })?;
    if let Some(oid) = dropped {
        if force {
            check_may_terminate(cx, &cx.txn.other_database_session_roles(oid))?;
        }
        cx.txn.drop_database(oid, name, force)?;
    }
    Ok(result)
}

/// PG `TerminateOtherDBBackends`: forcing a drop needs the right to signal every backend it ends.
fn check_may_terminate(cx: &ExecContext, targets: &[Oid]) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let graph = RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?;
    crate::session_fns::check_may_signal(&graph, cx.se.env.current_user(), targets, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    #[test]
    fn drop_tags_and_behavior() {
        assert_eq!(drop_tag(DropKind::Table), "DROP TABLE");
        assert_eq!(drop_tag(DropKind::MaterializedView), "DROP MATERIALIZED VIEW");
        assert_eq!(drop_tag(DropKind::Role), "DROP ROLE");
        assert_eq!(behavior_of(true), DropBehavior::Cascade);
        assert_eq!(behavior_of(false), DropBehavior::Restrict);
    }

    #[test]
    fn truncate_fk_error_matches_pg_wording() {
        let e = truncate_fk_error("c", "p");
        assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(e.message, "cannot truncate a table referenced in a foreign key constraint");
        assert_eq!(e.detail.as_deref(), Some("Table \"c\" references \"p\"."));
        assert_eq!(e.hint.as_deref(), Some("Truncate table \"c\" at the same time, or use TRUNCATE ... CASCADE."));
    }

    #[test]
    fn drop_database_if_exists_on_missing_is_notice() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrapped catalog");
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let r = exec_drop_database(&mut cx, "no_such_db", true, false).expect("IF EXISTS skip");
        assert_eq!(r.tag(), "DROP DATABASE");
        let notes = cx.se.take_notices();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].message, "database \"no_such_db\" does not exist, skipping");
        assert!(exec_drop_database(&mut cx, "no_such_db", false, false).is_err());
    }

    #[test]
    fn truncate_unknown_relation_is_internal_error() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrapped catalog");
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let t = BoundTruncate { tables: vec![999_999_999], named: vec![999_999_999], restart_identity: false, cascade: false };
        assert!(exec_truncate(&mut cx, &t).is_err());
    }
}
