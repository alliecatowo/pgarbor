//! Utility statements executed by the executor that need no session state (lease EXE-39): LOCK TABLE,
//! DO, CALL, maintenance commands. (Transaction control, SET/SHOW, PREPARE/EXECUTE, LISTEN/NOTIFY,
//! DISCARD are SESSION statements handled by the `pgarbor` crate and never reach the executor.)
//!
//! * [`exec_lock`] (`BoundLock{tables, mode, nowait}`): `perm::require_relation_privilege` first (see
//!   `perm.rs`), then for each table `ExecTxn::lock_relation(oid,
//!   core LockMode, policy)` with the mode mapped one-to-one from `pgarbor_sql::ir::LockMode`
//!   (`AccessShare`... `AccessExclusive`) and `WaitPolicy::NoWait` if `nowait` else `Block`; not
//!   acquired -> `error::relation_lock_not_available(name)` (55P03 `could not obtain lock on relation
//!   "t"`). Tag `LOCK TABLE`. (The "can only be used in transaction blocks" check is the session's.)
//! * [`exec_do`] / [`exec_call`]: run PL/pgSQL blocks and procedures (`crate::plpgsql`,
//!   `crate::plfunc`); tags `DO` / `CALL` (CALL with OUT / INOUT parameters returns one row).
//! * [`exec_maintenance`] (`MaintenanceKind`, `targets` = table OIDs, empty = all):
//!   - `Reindex`: for each target table (or the table of each target index) delete the entry data of
//!     its btree indexes (`rowstore::delete_relation_data(index)`) and rebuild them
//!     (`index_maint::build_index`); tag `REINDEX`;
//!   - `Cluster`: `[table]` or `[table, index]`; records the chosen index as `indisclustered`
//!     (clearing its siblings) via [`run_ddl`] and stores the rows in that index's order; tag `CLUSTER`;
//!   - `Checkpoint`: accepted no-ops (no dead tuples exist, no
//!     statistics are kept, durability is per commit); tags `VACUUM`, `ANALYZE`, `CHECKPOINT`.
use std::collections::{BTreeMap, HashSet};
use std::ops::Bound;

use pgarbor_catalog::model::{acl_mode, IndexMethod, ObjClass, Persistence, RelKind};
use pgarbor_catalog::builtin;
use pgarbor_catalog::partition;
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_catalog::CatalogVersion;
use pgarbor_common::kv::{KvIter, KvRead};
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::physical::{stored_row, HeapLayout};
use pgarbor_types::geometry::Geo;
use pgarbor_types::{Datum, TypeId};
use pgarbor_core::{LockMode as CoreLockMode, WaitPolicy};
use pgarbor_sql::ir::{BoundCall, BoundDo, BoundLock, LockMode, MaintenanceKind};

use crate::analyze::sizes::{self, Origin};
use crate::concurrent_index;
use crate::toast;
use crate::gist_order;
use crate::index_method::compared;
use crate::index_key;
use crate::txn::kv_scan_vec;
use crate::context::ExecContext;
use crate::heap_space::stored_columns;
use crate::ddl_driver::run_ddl;
use crate::error;
use crate::index_maint;
use crate::perm;
use crate::result::ExecResult;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::txn::ExecTxn;
use crate::tabledesc;

pub fn exec_lock(cx: &mut ExecContext, l: &BoundLock) -> Result<ExecResult> {
    // Every mode is allowed in a read-only transaction (utility.c `ClassifyUtilityCommandAsReadOnly`).
    let core_mode = core_lock_mode(l.mode);
    let mask = lock_acl_mask(l.mode);
    let policy = if l.nowait { WaitPolicy::NoWait } else { WaitPolicy::Block };
    for (&oid, (schema, written)) in l.tables.iter().zip(&l.names) {
        let name = {
            let rel = cx.se.env.snapshot().relation(oid).ok_or_else(|| error::relation_vanished(oid))?;
            if !lockable_kind(&rel.kind) {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot lock relation \"{}\"", rel.name),
                )
                .with_detail(format!("This operation is not supported for {}.", relkind_word(&rel.kind))));
            }
            rel.name.clone()
        };
        perm::require_relation_privilege(&cx.se, oid, mask, &[])?;
        cx.check_interrupts()?;
        if !cx.txn.lock_named_relation(oid, core_mode, policy)? {
            return Err(error::relation_lock_not_available(&name));
        }
        if !still_meant(cx, oid, schema.as_deref(), written, mask)? {
            cx.txn.unlock_relation(oid, core_mode)?;
            return Err(error::catalog_retry());
        }
        follow_definitions(cx)?;
        // `LOCK TABLE` accepts invalidations from concurrent commits (PG `AcceptInvalidationMessages`),
        // so `spi::in_own_snapshot` must not roll `cx.se.env` back to the caller's older snapshot.
        cx.stmt.inval_epoch = cx.stmt.inval_epoch.wrapping_add(1);
        if l.recursive.contains(&oid) {
            lock_descendants(cx, oid, core_mode, policy)?;
        }
        lock_view_sources(cx, oid, l, core_mode, policy, mask)?;
    }
    Ok(ExecResult::command("LOCK TABLE"))
}

/// Whether the relation just locked is still what the statement's name stands for (PG
/// `RangeVarGetRelidExtended`): while this one waited, another transaction may have dropped or renamed it,
/// or created one of that name earlier in the search path. A privilege revoked meanwhile is refused.
fn still_meant(cx: &mut ExecContext, oid: Oid, schema: Option<&str>, name: &str, mask: u32) -> Result<bool> {
    if !cx.txn.catalog_moved_on()? {
        return Ok(true);
    }
    let latest = cx.se.env.with_snapshot(latest_catalog(cx)?);
    let named = latest.lookup_class(schema, name)? == Some(ClassRef::Relation(oid));
    let (Some(bound), Some(now)) = (cx.se.env.snapshot().relation(oid), latest.snapshot().relation(oid)) else { return Ok(false) };
    let same = named && bound.view == now.view;
    if same {
        // PG `RangeVarCallbackForLockTable` checks again against the catalog of now.
        let bound = std::mem::replace(&mut cx.se.env, latest);
        let allowed = perm::require_relation_privilege(&cx.se, oid, mask, &[]);
        cx.se.env = bound;
        allowed?;
    }
    Ok(same)
}

/// PG `LockViewRecurse`: locking a view locks the tables and views its query reads.
fn lock_view_sources(cx: &mut ExecContext, root: Oid, l: &BoundLock, mode: CoreLockMode, policy: WaitPolicy, mask: u32) -> Result<()> {
    let env = cx.se.env.clone();
    let snap = env.snapshot();
    let mut pending = vec![root];
    let mut seen = vec![];
    while let Some(oid) = pending.pop() {
        let Some(parent) = snap.relation(oid) else { continue };
        let Some(view) = parent.view.as_ref() else { continue };
        let check_as = if parent.options.iter().any(|o| o == "security_invoker=true") {
            env.current_user()
        } else {
            parent.owner
        };
        for dep in &view.query.depends_on {
            let Some(rel) = snap.relation(dep.oid).filter(|_| dep.class == ObjClass::Relation) else { continue };
            if !lockable_kind(&rel.kind) || seen.contains(&(rel.oid, check_as)) {
                continue;
            }
            seen.push((rel.oid, check_as));
            perm::require_relation_privilege_as(&cx.se, rel.oid, mask, &[], Some(check_as))?;
            pending.push(rel.oid);
            cx.check_interrupts()?;
            if !cx.txn.lock_relation(rel.oid, mode, policy)? {
                return Err(error::relation_lock_not_available(&rel.name));
            }
            if l.recursive.contains(&rel.oid) {
                lock_descendants(cx, rel.oid, mode, policy)?;
            }
        }
    }
    Ok(())
}

/// PG `LockTableRecurse`: lock the inheritance descendants of `root`, which is locked. They are read
/// from the latest catalog, not the statement's: a child can have been committed while this statement
/// waited. Read again until it shows no new one, since the same can happen under a child.
fn lock_descendants(cx: &mut ExecContext, root: Oid, mode: CoreLockMode, policy: WaitPolicy) -> Result<()> {
    let mut locked = HashSet::new();
    loop {
        let snap = latest_catalog(cx)?;
        let held = locked.len();
        let mut pending = snap.inheritance_children(root);
        let mut seen = HashSet::new();
        while let Some(child) = pending.pop() {
            if !seen.insert(child) {
                continue;
            }
            pending.extend(snap.inheritance_children(child));
            if locked.insert(child) {
                cx.check_interrupts()?;
                if !cx.txn.lock_relation(child, mode, policy)? {
                    let name = snap.relation(child).map_or_else(|| child.to_string(), |r| r.name.clone());
                    return Err(error::relation_lock_not_available(&name));
                }
            }
        }
        if locked.len() == held {
            return Ok(());
        }
    }
}

/// The catalog as committed now, with the transaction's own changes.
pub(crate) fn latest_catalog(cx: &ExecContext) -> Result<CatalogSnapshot> {
    let latest = LatestKv(&*cx.txn);
    // Every change of the catalog gives it a new version. Under the same one the statement's is the latest,
    // unless it still reads a partition that is being detached.
    let held = cx.se.env.snapshot();
    if held.version() != CatalogVersion::ZERO && !held.reads_detaching() && pgarbor_catalog::persist::read_version(&latest)? == held.version() {
        return Ok(held.clone());
    }
    CatalogSnapshot::load(&latest)
}

/// For a lock taken in the middle of a statement: from here on read definitions as committed now, as PG does
/// when it accepts invalidation messages with a new lock. Without this the statement would search and maintain
/// the indexes that existed before the holder of the lock committed.
pub(crate) fn follow_definitions(cx: &mut ExecContext) -> Result<()> {
    if pgarbor_catalog::persist::read_version(&LatestKv(&*cx.txn))? != cx.se.env.snapshot().version() {
        let latest = latest_catalog(cx)?;
        cx.read_newer_catalog(latest);
    }
    Ok(())
}

/// The latest committed data merged with the transaction's writes, whatever its snapshot is.
struct LatestKv<'a>(&'a dyn ExecTxn);

impl KvRead for LatestKv<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let at = Bound::Included(key);
        Ok(self.0.latest_scan_vec(at, at, 1)?.pop().map(|(_, value)| value))
    }

    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(self.0.latest_scan_vec(lower, upper, usize::MAX)?.into_iter().map(Ok)))
    }
}

/// `DO` (PG `ExecuteDoStmt`): run the block with the PL/pgSQL interpreter. Transaction control is
/// allowed when the session marked the statement non-atomic (`cx.stmt.nonatomic`).
pub fn exec_do(cx: &mut ExecContext, d: &BoundDo) -> Result<ExecResult> {
    let language = cx.se.env.snapshot().language_by_name(&d.language);
    if let Some(l) = &language {
        let graph = pgarbor_catalog::acl::RoleGraph::build(cx.se.env.snapshot(), cx.se.env.database())?;
        pgarbor_catalog::ddl::ext_language::require_code_in_language(&graph, cx.se.env.current_user(), l)?;
    }
    // PG ExecuteDoStmt calls the language's inline handler; PL/pgSQL's is the only one with an engine.
    let runs_plpgsql = language.is_some_and(|l| {
        l.engine() == pgarbor_catalog::ext::LanguageEngine::PlPgSql
            && l.inline_handler == pgarbor_catalog::builtin::PLPGSQL_INLINE_HANDLER
    });
    if !runs_plpgsql {
        return Err(PgError::unimplemented("EXE-39", format!("DO blocks in language {}", d.language)));
    }
    // PG `ProcessUtility`: a subtransaction is a transaction block, which makes the call atomic.
    let nonatomic = std::mem::take(&mut cx.stmt.nonatomic) && cx.stmt.subxact_depth == 0;
    remember_boundary(cx, nonatomic);
    crate::plpgsql::run_inline(cx, &d.code, nonatomic)?;
    Ok(ExecResult::command("DO"))
}

/// `CALL proc(args)` (PG `ExecuteCallStmt`): evaluate the arguments (OUT positions are NULL
/// placeholders), run the procedure, and return one row of its OUT / INOUT parameters when it has
/// any.
pub fn exec_call(cx: &mut ExecContext, c: &BoundCall) -> Result<ExecResult> {
    let nonatomic = std::mem::take(&mut cx.stmt.nonatomic);
    let f = crate::plfunc::lookup(cx, c.procedure)?;
    crate::perm::require_function_privilege(&cx.se, &f)?;
    // PG `ExecuteCallStmt`: a SECURITY DEFINER procedure, or one with a SET clause, runs atomically.
    let nonatomic = nonatomic && cx.stmt.subxact_depth == 0 && !f.security_definer && f.config.is_empty();
    remember_boundary(cx, nonatomic);
    let mut args = Vec::with_capacity(c.args.len());
    let mut arg_types = Vec::with_capacity(c.args.len());
    for a in &c.args {
        args.push(crate::eval::eval_standalone(cx, a, &[])?);
        arg_types.push(a.ty);
    }
    let _guard = crate::plfunc::DepthGuard::enter(crate::plfunc::CALL_FRAME)?;
    let outs = &c.columns;
    let values: Vec<Datum> = crate::plfunc::with_function_context(cx, &f, |cx| Ok(match f.language {
        crate::plfunc::LANG_PLPGSQL => crate::plpgsql::call_procedure(cx, &f, args, arg_types.clone(), nonatomic)?,
        crate::plfunc::LANG_SQL => {
            let in_args: Vec<Datum> = f
                .args
                .iter()
                .zip(args.iter())
                .filter(|(a, _)| !matches!(a.mode, pgarbor_catalog::model::ArgMode::Out | pgarbor_catalog::model::ArgMode::Table))
                .map(|(_, v)| v.clone())
                .collect();
            let in_types: Vec<TypeId> = f
                .args
                .iter()
                .zip(arg_types.iter())
                .filter(|(a, _)| !matches!(a.mode, pgarbor_catalog::model::ArgMode::Out | pgarbor_catalog::model::ArgMode::Table))
                .map(|(_, t)| *t)
                .collect();
            let rt = if outs.is_empty() { TypeId::of(pgarbor_types::oids::VOID) } else { TypeId::of(pgarbor_types::oids::RECORD) };
            let out = crate::plfunc::call_sql_function_for_call(cx, &f, &in_args, &in_types, rt)?;
            if outs.is_empty() {
                Vec::new()
            } else if outs.len() == 1 {
                match out {
                    Datum::Record(v) if v.len() == 1 => v.into_fields(),
                    other => vec![other],
                }
            } else {
                match out {
                    Datum::Record(v) => v.into_fields(),
                    _ => vec![Datum::Null; outs.len()],
                }
            }
        }
        _ => return Err(PgError::unimplemented("EXE-39", "CALL of a procedure in this language")),
    }))?;
    if outs.is_empty() {
        return Ok(ExecResult::command("CALL"));
    }
    let desc: Vec<pgarbor_plan::plan::ColumnDesc> = outs
        .iter()
        .map(|c| pgarbor_plan::plan::ColumnDesc { name: c.name.clone(), type_id: c.ty, table_oid: 0, column_attnum: 0 })
        .collect();
    Ok(ExecResult::Rows { desc, rows: vec![values], tag: "CALL".to_string() })
}

/// Keep the catalog of the running transaction's start for a later `ROLLBACK`.
fn remember_boundary(cx: &mut ExecContext, nonatomic: bool) {
    if nonatomic && cx.stmt.boundary_env.is_none() {
        cx.stmt.boundary_env = Some(cx.se.env.clone());
    }
}

/// COMMIT / ROLLBACK inside a non-atomic procedure or DO block (PG `_SPI_commit` /
/// `_SPI_rollback`). `chain` keeps the characteristics of the ended transaction.
pub fn procedure_txn_control(cx: &mut ExecContext, commit: bool, chain: bool) -> Result<()> {
    restart_transaction(cx, commit, &|defaults| (!chain).then_some(defaults))
}

/// End the transaction of a statement that goes on in another one. `options` makes the characteristics
/// of the next from the session's defaults; None keeps those of the ended one.
pub(crate) fn restart_transaction(
    cx: &mut ExecContext,
    commit: bool,
    options: &dyn Fn(pgarbor_core::types::TxnOptions) -> Option<pgarbor_core::types::TxnOptions>,
) -> Result<()> {
    if cx.stmt.subxact_depth > 0 {
        let verb = if commit { "commit" } else { "roll back" };
        return Err(PgError::new(
            SqlState(*b"2D000"),
            format!("cannot {verb} while a subtransaction is active"),
        ));
    }
    if cx.stmt.writable_loops > 0 {
        return Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cannot perform transaction commands inside a cursor loop that is not read-only",
        ));
    }
    crate::cursors::hold_pinned(cx)?;
    if commit {
        // A deferred trigger may declare a cursor, and the query of a cursor may postpone triggers.
        loop {
            crate::after::fire_deferred(cx, true)?;
            if !crate::cursors::hold_declared(cx)? {
                break;
            }
        }
    }
    crate::cursors::end_transaction(cx.se.services.session_key());
    if commit {
        crate::temp::on_commit(cx)?;
    }
    cx.stmt.ended_transaction = true;
    cx.stmt.boundaries += 1;
    cx.stmt.snapshot_unused = true;
    let guc = cx.se.guc;
    let services = cx.se.services;
    cx.txn.end_and_restart(commit, &mut |committed| {
        services.transaction_ended(committed);
        let defaults = guc.transaction_boundary(committed)?;
        Ok(options(defaults))
    })?;
    if commit {
        cx.se.env = cx.se.env.clone().with_committed(None);
    } else if let Some(env) = &cx.stmt.boundary_env {
        cx.se.env = env.clone();
    }
    // The boundary ended `SET LOCAL` values, so the rest of the procedure runs as what is left.
    adopt_session_role(cx)?;
    if commit {
        cx.stmt.boundary_env = Some(cx.se.env.clone());
    }
    cx.stmt.deferred.end_transaction();
    cx.stmt.tables.borrow_mut().clear();
    cx.stmt.view = None;
    crate::spi::follow_catalog(cx)?;
    Ok(())
}

/// Re-read the current user and `search_path` from the session settings.
fn adopt_session_role(cx: &mut ExecContext) -> Result<()> {
    let Some(role) = cx.se.guc.get("role_oid") else {
        return Err(PgError::internal("session settings have no role_oid"));
    };
    let user = match role.parse::<Oid>() {
        Ok(0) => cx.se.env.session_user(),
        Ok(oid) => oid,
        Err(_) => return Err(PgError::internal("role_oid setting is not an OID")),
    };
    let Some(path) = cx.se.guc.get("search_path") else {
        return Err(PgError::internal("session settings have no search_path"));
    };
    let path = pgarbor_catalog::search_path::SearchPath::parse(&path)?;
    cx.se.env = cx.se.env.with_current_user(user, &path)?;
    // Refresh statement masking if `SET LOCAL ROLE` reverted at the transaction boundary.
    crate::spi::sync_masking_role(cx);
    Ok(())
}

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
            // Every commit is durable already: the checkpoint that was asked for is complete.
            if let Some(stats) = cx.txn.stats() {
                stats.server().checkpoint();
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

/// Map the SQL lock mode onto the core lock manager's mode (one-to-one).
fn core_lock_mode(mode: LockMode) -> CoreLockMode {
    match mode {
        LockMode::AccessShare => CoreLockMode::AccessShare,
        LockMode::RowShare => CoreLockMode::RowShare,
        LockMode::RowExclusive => CoreLockMode::RowExclusive,
        LockMode::ShareUpdateExclusive => CoreLockMode::ShareUpdateExclusive,
        LockMode::Share => CoreLockMode::Share,
        LockMode::ShareRowExclusive => CoreLockMode::ShareRowExclusive,
        LockMode::Exclusive => CoreLockMode::Exclusive,
        LockMode::AccessExclusive => CoreLockMode::AccessExclusive,
    }
}

/// PG lock level number (storage/lockdefs.h): AccessShareLock = 1 ... AccessExclusiveLock = 8.
fn lock_level(mode: LockMode) -> u8 {
    match mode {
        LockMode::AccessShare => 1,
        LockMode::RowShare => 2,
        LockMode::RowExclusive => 3,
        LockMode::ShareUpdateExclusive => 4,
        LockMode::Share => 5,
        LockMode::ShareRowExclusive => 6,
        LockMode::Exclusive => 7,
        LockMode::AccessExclusive => 8,
    }
}

/// Privilege bits, ANY of which permits LOCK TABLE in `mode` (commands/lockcmds.c
/// `LockTableAclCheck`): MAINTAIN, UPDATE, DELETE or TRUNCATE for every mode; SELECT additionally
/// for ACCESS SHARE; INSERT additionally up to ROW EXCLUSIVE.
fn lock_acl_mask(mode: LockMode) -> u32 {
    let level = lock_level(mode);
    let mut mask = acl_mode::MAINTAIN | acl_mode::UPDATE | acl_mode::DELETE | acl_mode::TRUNCATE;
    if level <= 1 {
        mask |= acl_mode::SELECT;
    }
    if level <= 3 {
        mask |= acl_mode::INSERT;
    }
    mask
}

/// Relation kinds LOCK TABLE accepts (lockcmds.c `RangeVarCallbackForLockTable`).
fn lockable_kind(kind: &RelKind) -> bool {
    matches!(kind, RelKind::Table | RelKind::PartitionedTable | RelKind::View)
}

/// Plural noun used in the `This operation is not supported for ...` detail (PG `errdetail_relkind_not_supported`).
fn relkind_word(kind: &RelKind) -> &'static str {
    match kind {
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Sequence => "sequences",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::Toast => "TOAST tables",
        _ => "this kind of relation",
    }
}

/// One table to rebuild: its OID, name and the index OIDs to rebuild on it.
struct ReindexItem {
    table: Oid,
    name: String,
    indexes: Vec<Oid>,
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
fn partition_items(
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
fn reindex(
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
fn reindex_tablespace(cx: &mut ExecContext, name: Option<&str>) -> Result<Option<Oid>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    #[test]
    fn lock_mode_maps_one_to_one() {
        assert_eq!(core_lock_mode(LockMode::AccessShare), CoreLockMode::AccessShare);
        assert_eq!(core_lock_mode(LockMode::ShareRowExclusive), CoreLockMode::ShareRowExclusive);
        assert_eq!(core_lock_mode(LockMode::AccessExclusive), CoreLockMode::AccessExclusive);
    }

    #[test]
    fn call_consumes_nonatomic_mode_even_when_lookup_fails() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        cx.stmt.nonatomic = true;
        let call = BoundCall { procedure: 0, name: "missing".into(), args: Vec::new(), outputs: Vec::new(), columns: Vec::new() };
        assert!(exec_call(&mut cx, &call).is_err());
        assert!(!cx.stmt.nonatomic);
    }

    #[test]
    fn lock_write_modes_are_above_row_exclusive() {
        assert!(lock_level(LockMode::RowExclusive) <= 3);
        assert!(lock_level(LockMode::ShareUpdateExclusive) > 3);
        assert!(lock_level(LockMode::AccessExclusive) > 3);
    }

    #[test]
    fn lock_acl_mask_follows_lockcmds() {
        let access_share = lock_acl_mask(LockMode::AccessShare);
        assert!(access_share & acl_mode::SELECT != 0);
        assert!(access_share & acl_mode::INSERT != 0);
        let row_exclusive = lock_acl_mask(LockMode::RowExclusive);
        assert!(row_exclusive & acl_mode::SELECT == 0);
        assert!(row_exclusive & acl_mode::INSERT != 0);
        let share = lock_acl_mask(LockMode::Share);
        assert!(share & (acl_mode::SELECT | acl_mode::INSERT) == 0);
        assert!(share & acl_mode::TRUNCATE != 0);
        assert!(share & acl_mode::MAINTAIN != 0);
    }

    #[test]
    fn maintenance_tags_without_work() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        assert_eq!(exec_maintenance(&mut cx, MaintenanceKind::Cluster { verbose: false }, &[], None).unwrap().tag(), "CLUSTER");
        assert_eq!(exec_maintenance(&mut cx, MaintenanceKind::Checkpoint, &[], None).unwrap().tag(), "CHECKPOINT");
    }

    #[test]
    fn reindex_empty_catalog_is_tagged() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        assert_eq!(exec_maintenance(&mut cx, MaintenanceKind::Reindex, &[], None).unwrap().tag(), "REINDEX");
    }

    #[test]
    fn reindex_unknown_oid_is_error() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        assert!(exec_maintenance(&mut cx, MaintenanceKind::Reindex, &[999_999], None).is_err());
    }

    #[test]
    fn lock_unknown_oid_is_error() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let stmt = BoundLock { tables: vec![999_999], names: vec![(None, "gone".into())], recursive: Vec::new(), mode: LockMode::AccessShare, nowait: false };
        assert!(exec_lock(&mut cx, &stmt).is_err());
    }

    #[test]
    fn lock_catalog_table_is_tagged() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        // pg_class is OID 1259 and readable by everyone.
        let stmt = BoundLock { tables: vec![1259], names: vec![(None, "pg_class".into())], recursive: Vec::new(), mode: LockMode::AccessShare, nowait: true };
        assert_eq!(exec_lock(&mut cx, &stmt).unwrap().tag(), "LOCK TABLE");
    }

    #[test]
    fn do_runs_plpgsql() {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let g = NoGuc;
        let s = NoServices;
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let d = BoundDo { language: "plpgsql".to_string(), code: "BEGIN NULL; END".to_string() };
        assert_eq!(exec_do(&mut cx, &d).map(|r| r.tag().to_string()).ok().as_deref(), Some("DO"));
        let bad = BoundDo { language: "plpgsql".to_string(), code: "BEGIN RAISE EXCEPTION 'boom'; END".to_string() };
        assert_eq!(exec_do(&mut cx, &bad).err().map(|e| e.into_inner().message), Some("boom".to_string()));
    }
}
