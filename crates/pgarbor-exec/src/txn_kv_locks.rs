//! Relation/catalog locking and snapshot-renewal helpers for [`ExecTxn`] over `TxnKv`.
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, RelId, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::txn::TxnSnapshot;
use pgarbor_core::{LockOutcome, TxnKv, WaitPolicy};

use super::super::{ExecTxn, LatestRead};

/// ROW EXCLUSIVE on a sequence being advanced (PG `init_sequence`), so ALTER SEQUENCE and DROP wait.
/// After a wait the caller's sequence parameters may be stale: the statement starts again. Unlike DML
/// this does not look at the catalog otherwise: `nextval` keeps working in an older snapshot.
pub(super) fn lock_sequence(kv: &mut TxnKv<'_>, relid: RelId) -> Result<()> {
    kv.txn().check_not_failed()?;
    let mode = LockMode::RowExclusive;
    if kv.txn_mut().lock_relation(relid, mode, WaitPolicy::NoWait)? != pgarbor_core::AcquireResult::NotAvailable {
        return Ok(());
    }
    kv.txn_mut().lock_relation(relid, mode, WaitPolicy::Block)?;
    if kv.txn().isolation().uses_statement_snapshot() && !kv.txn().output_left() && !kv.txn().snapshot_matches_head(None)? {
        return Err(crate::error::catalog_retry());
    }
    Ok(())
}

/// Whether catalog changes committed since the statement was bound matter to writing `relid`. Other sessions
/// creating and dropping what the statement does not use must not start it again.
pub fn catalog_change_concerns(kv: &TxnKv<'_>, relid: RelId) -> Result<bool> {
    let (local, shared) = (pgarbor_catalog::ddl_lock_key(), pgarbor_catalog::shared_ddl_lock_key());
    if kv.txn().catalog_matches_head(&[&local, &shared])? {
        return Ok(false);
    }
    if !kv.txn().storage_matches_head(relid) {
        return Ok(true);
    }
    // With catalog changes of its own the transaction holds the lock: nobody else commits any.
    let basis = kv.txn().statement_basis().filter(|_| !kv.txn().holds_key(&local));
    let Some(bound) = basis.as_ref().and_then(|b| b.0.downcast_ref::<CatalogSnapshot>()) else { return Ok(true) };
    let head = pgarbor_catalog::persist::load_data(&crate::ddl_driver::LatestCatalog { txn: kv })?;
    Ok(pgarbor_catalog::invalidation::writes_differ(bound.data(), &head, relid))
}

/// Move the statement snapshot to the latest commit. If the catalog the statement was bound against
/// changed since, the statement starts again. False when the snapshot had to stay.
pub(super) fn renew_snapshot(kv: &mut TxnKv<'_>) -> Result<bool> {
    if kv.txn().snapshot_matches_head(None)? {
        return Ok(true);
    }
    let (local, shared) = (pgarbor_catalog::ddl_lock_key(), pgarbor_catalog::shared_ddl_lock_key());
    if kv.txn().snapshot_matches_head(Some(&[&local, &shared]))? {
        kv.txn_mut().renew_statement_snapshot()?;
        return Ok(true);
    }
    // With the lock on this database's catalog the statement may have written rows, which a restart
    // would not undo. Only the shared catalogs can have changed then.
    if kv.txn().catalog_written_this_statement() || kv.txn().output_left() { Ok(false) } else { Err(crate::error::catalog_retry()) }
}

/// Lock a catalog version key for the rest of the transaction; a version committed after this
/// statement's snapshot makes the statement start again, unless it has already written catalog rows. Parallel DDL shares the lock, everything else takes it alone.
pub(super) fn lock_catalog_version(kv: &mut TxnKv<'_>, key: &[u8], mode: LockMode) -> Result<()> {
    let written = kv.txn().catalog_written_this_statement();
    match kv.txn_mut().lock_key(key, mode, WaitPolicy::Block)? {
        LockOutcome::Unchanged => Ok(()),
        LockOutcome::Changed(_) if written => Ok(()),
        LockOutcome::Changed(_) => Err(crate::error::catalog_retry()),
        LockOutcome::NotAvailable => Err(PgError::internal("DDL lock reported NotAvailable under Block policy")),
    }
}

pub(super) fn lock_current(kv: &mut TxnKv<'_>, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<LatestRead> {
    kv.txn().check_not_failed()?;
    let outcome = kv.txn_mut().lock_key(key, mode, policy)?;
    let latest = match outcome {
        LockOutcome::NotAvailable => return Ok(LatestRead::NotAvailable),
        LockOutcome::Unchanged => {
            let value = TxnKv::get_untracked(kv, key)?;
            return Ok(LatestRead::Locked { value, changed: false });
        }
        LockOutcome::Changed(latest) => latest,
    };
    Ok(match kv.txn().overlay().get(key) {
        Some(mine) => LatestRead::Locked { value: mine.map(|v| v.to_vec()), changed: false },
        None => LatestRead::Locked { value: latest, changed: true },
    })
}

pub(super) fn lock_more(kv: &mut TxnKv<'_>, relid: RelId, mode: LockMode) -> Result<bool> {
    if kv.txn_mut().lock_relation(relid, mode, WaitPolicy::NoWait)? != pgarbor_core::AcquireResult::NotAvailable {
        return Ok(false);
    }
    kv.txn_mut().lock_relation(relid, mode, WaitPolicy::Block)?;
    Ok(kv.txn().isolation().uses_statement_snapshot() && !kv.txn().snapshot_matches_head(None)?)
}

pub(super) fn lock_relation(kv: &mut TxnKv<'_>, relid: RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> {
    kv.txn().check_not_failed()?;
    // Ask without waiting first: what a statement must redo depends on whether it waited.
    let mut waited = false;
    let mut res = kv.txn_mut().lock_relation(relid, mode, WaitPolicy::NoWait)?;
    if res == pgarbor_core::AcquireResult::NotAvailable && policy == WaitPolicy::Block {
        res = kv.txn_mut().lock_relation(relid, mode, policy)?;
        waited = true;
    }
    if res == pgarbor_core::AcquireResult::NotAvailable {
        return Ok(false);
    }
    // PG takes a statement snapshot after its table locks. A READ COMMITTED statement that
    // waited for one starts again so it sees what the lock holder committed (DDL, TRUNCATE).
    // Transaction snapshots keep their view of the rows, but not of the catalog.
    // (Other modes belong to utility statements, whose snapshot PG takes before they lock.)
    let stale_reader = waited
        && matches!(mode, LockMode::AccessShare | LockMode::RowShare | LockMode::RowExclusive)
        && kv.txn().isolation().uses_statement_snapshot()
        && !kv.txn().snapshot_matches_head(None)?;
    let keeps_snapshot = !kv.txn().isolation().uses_statement_snapshot();
    // After a wait the holder's own changes are what a transaction snapshot must be bound against again.
    let stale_writer = if waited && keeps_snapshot {
        !kv.txn().catalog_matches_head(&[&pgarbor_catalog::ddl_lock_key(), &pgarbor_catalog::shared_ddl_lock_key()])?
    } else {
        mode == LockMode::RowExclusive && catalog_change_concerns(kv, relid)?
    };
    // The attempt is undone, so what it wrote, the catalog too, does not keep it from being run again.
    // Only output that has left does.
    if (stale_reader || stale_writer) && !kv.txn().output_left() {
        return Err(crate::error::catalog_retry());
    }
    let utility = matches!(
        mode,
        LockMode::ShareUpdateExclusive
            | LockMode::Share
            | LockMode::ShareRowExclusive
            | LockMode::Exclusive
            | LockMode::AccessExclusive
    );
    if utility && policy != WaitPolicy::SkipLocked && kv.txn().may_renew_snapshot() {
        renew_snapshot(kv)?;
    }
    Ok(true)
}

pub(super) fn ensure_rewrite_snapshot(kv: &mut TxnKv<'_>, tables: &[RelId]) -> Result<()> {
    if kv.txn().may_renew_snapshot() && renew_snapshot(kv)? {
        return Ok(());
    }
    for table in tables {
        if !kv.txn().relation_matches_head(*table)? {
            // A restart would not undo what the statement has written to the catalog.
            return Err(match kv.txn().catalog_written_this_statement() {
                true => PgError::new(pgarbor_common::SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"),
                false => crate::error::catalog_retry(),
            });
        }
    }
    Ok(())
}

pub(super) fn begin_table_read(kv: &mut TxnKv<'_>, tables: &[RelId]) -> Result<Option<TxnSnapshot>> {
    if kv.txn().may_renew_snapshot() && renew_snapshot(kv)? {
        return Ok(None);
    }
    let mut stale = false;
    for table in tables {
        if !kv.txn().relation_matches_head(*table)? {
            kv.txn_mut().note_indexed_later(*table);
            stale = true;
        }
    }
    if stale { kv.txn_mut().begin_latest_read() } else { Ok(None) }
}

pub(super) fn lock_object_name(kv: &mut TxnKv<'_>, namespace: Oid, name: &str) -> Result<()> {
    kv.txn().check_not_failed()?;
    let mut key = b"cat:name:".to_vec();
    key.extend_from_slice(&namespace.to_be_bytes());
    key.extend_from_slice(name.as_bytes());
    kv.txn_mut().lock_key(&key, LockMode::ForUpdate, WaitPolicy::Block)?;
    Ok(())
}

pub(super) fn lock_ddl(kv: &mut TxnKv<'_>) -> Result<()> {
    kv.txn().check_not_failed()?;
    let mode = if kv.txn().parallel_ddl() { LockMode::ForShare } else { LockMode::ForUpdate };
    let key = pgarbor_catalog::ddl_lock_key();
    // The holder of the catalog lock may go on to lock a table this statement has locked. Sleeping
    // with the table lock would deadlock the two, where PostgreSQL, without a catalog lock, has
    // neither wait for the other.
    if !kv.txn().holds_key(&key) && kv.txn().can_yield_schema_locks() {
        let written = kv.txn().catalog_written_this_statement();
        match kv.txn_mut().lock_key(&key, mode, WaitPolicy::SkipLocked)? {
            LockOutcome::Unchanged => return Ok(()),
            LockOutcome::Changed(_) if written => return Ok(()),
            LockOutcome::Changed(_) => return Err(crate::error::catalog_retry()),
            LockOutcome::NotAvailable => {
                kv.txn_mut().yield_schema_locks()?;
                // In `mode`, not just until no writer is left: parallel DDL shares the lock.
                kv.txn_mut().lock_key(&key, mode, WaitPolicy::Block)?;
                kv.txn_mut().release_key(&key)?;
                return Err(crate::error::catalog_retry());
            }
        }
    }
    lock_catalog_version(kv, &key, mode)
}

pub(super) fn lock_ddl_if_free(kv: &mut TxnKv<'_>) -> Result<bool> {
    kv.txn().check_not_failed()?;
    let written = kv.txn().catalog_written_this_statement();
    let mode = if kv.txn().parallel_ddl() { LockMode::ForShare } else { LockMode::ForUpdate };
    match kv.txn_mut().lock_key(&pgarbor_catalog::ddl_lock_key(), mode, WaitPolicy::SkipLocked)? {
        LockOutcome::Unchanged => Ok(true),
        LockOutcome::Changed(_) if written => Ok(true),
        LockOutcome::Changed(_) => Err(crate::error::catalog_retry()),
        LockOutcome::NotAvailable => Ok(false),
    }
}

pub(super) fn try_lock_ddl(kv: &mut TxnKv<'_>, shared_catalogs: bool) -> Result<bool> {
    kv.txn().check_not_failed()?;
    // A transaction that will not write keeps nobody's schema change waiting.
    if kv.catalog_moved_on()? {
        return Ok(false);
    }
    let mode = if kv.txn().parallel_ddl() { LockMode::ForShare } else { LockMode::ForUpdate };
    let key = pgarbor_catalog::ddl_lock_key();
    if kv.txn_mut().lock_key(&key, mode, WaitPolicy::SkipLocked)? != LockOutcome::Unchanged {
        return Ok(false);
    }
    if !shared_catalogs {
        return Ok(true);
    }
    let key = pgarbor_catalog::shared_ddl_lock_key();
    Ok(kv.txn_mut().lock_key(&key, LockMode::ForUpdate, WaitPolicy::SkipLocked)? == LockOutcome::Unchanged)
}

pub(super) fn lock_shared_ddl(kv: &mut TxnKv<'_>) -> Result<()> {
    kv.txn().check_not_failed()?;
    lock_catalog_version(kv, &pgarbor_catalog::shared_ddl_lock_key(), LockMode::ForUpdate)
}
