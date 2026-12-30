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
use std::collections::HashSet;
use std::ops::Bound;

use pgarbor_catalog::model::{acl_mode, ObjClass, RelKind};
use pgarbor_catalog::snapshot::{CatalogSnapshot, ClassRef};
use pgarbor_catalog::CatalogVersion;
use pgarbor_common::kv::{KvIter, KvRead};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::{LockMode as CoreLockMode, WaitPolicy};
use pgarbor_sql::ir::{BoundCall, BoundDo, BoundLock, LockMode};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::error;
use crate::perm;
use crate::result::ExecResult;
use crate::txn::ExecTxn;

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


#[path = "utility_cluster.rs"]
mod cluster;
#[path = "utility_reindex.rs"]
mod reindex;

pub use self::cluster::exec_maintenance;
pub(crate) use self::cluster::PG_MAINTAIN_ROLE;
pub use self::reindex::check_partitioned_reindex;
pub(crate) use self::reindex::{
    new_filenodes, rebuild_after_rewrite, rebuilt_for_index, rewritten, rewritten_toast,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_sql::ir::MaintenanceKind;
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
