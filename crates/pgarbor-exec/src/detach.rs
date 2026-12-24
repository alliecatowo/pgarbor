//! ALTER TABLE ... DETACH PARTITION CONCURRENTLY and FINALIZE (PG `ATExecDetachPartition`,
//! `ATExecDetachPartitionFinalize`): a partition leaves while other sessions go on using the table.
//!
//! The first transaction marks the detach as pending. Statements that start later do not read the
//! partition or route rows to it, foreign keys no longer find their rows there, and a CHECK constraint says
//! what the partition bound says. Transactions that keep an older snapshot still read it. Once every
//! transaction that has used the table has ended, a second transaction makes the partition a table of its
//! own. If it is cancelled before that, the detach stays pending until FINALIZE.
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::locks::LockMode;

use crate::concurrent_index::{change_catalog, next_transaction, refresh, wait_for_lockers};
use crate::context::ExecContext;
use crate::error::is_catalog_retry;
use crate::rel_locks;

/// The second transaction, after the statement has marked the detach of `partition` as pending.
pub(crate) fn complete(cx: &mut ExecContext, parent: Oid, partition: Oid) -> Result<()> {
    let name = |cx: &ExecContext, oid| cx.se.env.snapshot().relation(oid).map(|r| r.name.clone()).unwrap_or_default();
    let (parent_name, partition_name) = (name(cx, parent), name(cx, partition));
    next_transaction(cx, true)?;
    // Whatever was planned with the partition holds a lock on the parent. Nothing keeps out statements
    // that come later: they do without the partition.
    wait_for_lockers(cx, parent, LockMode::AccessExclusive)?;
    as_of_now(cx, |cx| rel_locks::lock_relation(cx, parent, LockMode::ShareUpdateExclusive))?;
    as_of_now(cx, |cx| rel_locks::lock_relation(cx, partition, LockMode::AccessExclusive))?;
    let removed = |what: &str, name: &str| {
        let message = format!("{what} \"{name}\" was removed concurrently");
        Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, message))
    };
    if cx.se.env.snapshot().relation(parent).is_none() {
        return removed("partitioned table", &parent_name);
    }
    if cx.se.env.snapshot().relation(partition).is_none() {
        return removed("partition", &partition_name);
    }
    as_of_now(cx, |cx| rel_locks::lock_referenced_tables(cx, parent))?;
    as_of_now(cx, |cx| rel_locks::lock_removed_references(cx, parent))?;
    change_catalog(cx, |ddl| ddl.finalize_detach_partition(parent, partition))
}

/// Take locks, and read the catalog that is committed by then.
fn as_of_now(cx: &mut ExecContext, lock: impl Fn(&mut ExecContext) -> Result<()>) -> Result<()> {
    loop {
        match lock(cx) {
            Err(e) if is_catalog_retry(&e) => refresh(cx)?,
            locked => return locked,
        }
    }
}

/// FINALIZE can follow a cancelled detach at once, so it waits here for the transactions that read the
/// partition under a snapshot from before the detach.
pub(crate) fn wait_for_readers(cx: &mut ExecContext) -> Result<()> {
    match cx.txn.data_snapshot() {
        Some(now) => cx.txn.wait_for_readers_as_of(&now),
        None => Ok(()),
    }
}
