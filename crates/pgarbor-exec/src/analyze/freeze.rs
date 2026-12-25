//! What VACUUM freezes (PG `vacuum_get_cutoffs`, `vac_update_relstats`, `vac_update_datfrozenxid`).
//!
//! A frozen row keeps its `xmin`, so what is frozen is kept per relation: the rows of transactions
//! below `freeze_limit` are. `relfrozenxid` is then the oldest id of a row that is not, else the
//! oldest transaction running when VACUUM looked. `vacuum_freeze_table_age` only makes PostgreSQL
//! read pages it would otherwise skip, which has no effect on either value here.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::ObjKind;
use pgarbor_catalog::persist::keys::object_key;
use pgarbor_common::xid_horizon::FIRST_NORMAL_XID;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::BoundVacuum;

use crate::context::ExecContext;
use crate::heap_space;
use crate::utility::PG_MAINTAIN_ROLE;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::TableDesc;

/// How far one relation is frozen after a VACUUM.
#[derive(Clone, Copy, Debug)]
pub(super) struct Frozen {
    pub frozen_xid: u64,
    pub freeze_limit: u64,
}

/// The age a row has to have to be frozen.
fn freeze_min_age(cx: &ExecContext, v: &BoundVacuum) -> u64 {
    if v.freeze {
        return 0;
    }
    let setting = cx.se.guc.get("vacuum_freeze_min_age").and_then(|t| t.parse::<u64>().ok());
    let max_age = cx.se.guc.get("autovacuum_freeze_max_age").and_then(|t| t.parse::<u64>().ok());
    // PG `vacuum_get_cutoffs`: half of `autovacuum_freeze_max_age` at the most, or a vacuum forced by a
    // table's age would not make it young enough.
    setting.unwrap_or(50_000_000).min(max_age.unwrap_or(200_000_000) / 2)
}

/// What VACUUM records for the table `td` whose rows it has just read.
pub(super) fn table(cx: &mut ExecContext, v: &BoundVacuum, td: &TableDesc) -> Result<Frozen> {
    // PG `OldestXmin`: nothing is frozen at or past the oldest transaction a session, a prepared one
    // included, still counts as running.
    let oldest_running = heap_space::removable_before(cx, td.oid);
    let limit = cx.txn.next_txn_id().saturating_sub(freeze_min_age(cx, v)).max(FIRST_NORMAL_XID).min(oldest_running);
    let snap = cx.se.env.snapshot().clone();
    let freeze_limit = snap.relation_stats(td.oid).map_or(0, |s| s.freeze_limit).max(limit);
    let mut oldest_unfrozen = oldest_running;
    // With every finished transaction below the limit no row needs a look.
    if freeze_limit < oldest_running {
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, cx);
        let mut cursor = HeapCursor::by_rowid(td.oid);
        let mut ticks = 0u32;
        while let Some((_, version, _)) = cursor.next_version(&mut ex, td, None)? {
            ex.tick(&mut ticks)?;
            if version.xmin >= freeze_limit {
                oldest_unfrozen = oldest_unfrozen.min(version.xmin);
            }
        }
    }
    let oldest = cx.txn.oldest_xid();
    let before = snap.relation(td.oid).map_or(oldest, |r| snap.relfrozenxid(r, oldest));
    Ok(Frozen { frozen_xid: oldest_unfrozen.max(before), freeze_limit })
}

/// The end of a VACUUM: move `datfrozenxid` of the connected database, and the `relfrozenxid` of
/// its catalogs when the whole database was frozen.
pub(crate) fn finish(cx: &mut ExecContext, v: &BoundVacuum) -> Result<()> {
    if !v.vacuum || v.skip_database_stats {
        return Ok(());
    }
    let database: Oid = cx.se.env.database();
    // PostgreSQL locks the database's row before it looks whether there is anything to move.
    if !cx.txn.wait_for_inplace_update(&object_key(ObjKind::Database, database))? {
        return Ok(());
    }
    // A concurrent GRANT on pg_database commits before releasing the inplace lock, advancing the
    // catalog version; refresh so we see it and do not skip updating datfrozenxid.
    if cx.txn.catalog_moved_on()? {
        crate::concurrent_index::refresh(cx)?;
    }
    let oldest = cx.txn.oldest_xid();
    let oldest_running = cx.txn.removable_before(false);
    let mut whole = v.targets.is_empty() && !v.only_database_stats && freeze_min_age(cx, v) == 0;
    let snap = cx.se.env.snapshot();
    // The catalogs are frozen only by a role that may vacuum all of them, the shared ones included
    // (PG `vacuum_is_permitted_for_relation`).
    if whole {
        let graph = RoleGraph::build(snap, database)?;
        let user = cx.se.env.current_user();
        whole = graph.is_superuser(user) || graph.has_privs_of_role(user, PG_MAINTAIN_ROLE)?;
    }
    let before = (snap.catalog_relfrozenxid(database, oldest), snap.datfrozenxid(database, oldest));
    let catalogs = if whole { oldest_running.max(before.0) } else { before.0 };
    let all = snap.oldest_relfrozenxid(catalogs, oldest).max(before.1);
    // A database without a stored row has nothing to move.
    if (catalogs, all) == before || !snap.data().databases.contains_key(&database) {
        return Ok(());
    }
    // The lock of the schema is not waited for, since PostgreSQL has none: what another session keeps, the next VACUUM records.
    if cx.txn.try_lock_ddl(true)? {
        crate::ddl_driver::run_ddl(cx, move |d| d.set_database_frozen_xids(database, catalogs, all))?;
    }
    Ok(())
}
