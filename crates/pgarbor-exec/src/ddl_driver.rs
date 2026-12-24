//! The catalog write protocol for ONE DDL statement (catalog contract, "Transactions, concurrency and
//! invalidation"). Fully implemented, frozen (v1).
//!
//! [`run_ddl`] does, in order:
//! 1. `cx.txn.lock_ddl()` - the per-branch catalog write lock; on a concurrent catalog change it fails
//!    with `error::catalog_retry()` (the SESSION retries the whole statement after re-snapshotting under
//!    READ COMMITTED; step 2 of the protocol);
//! 2. `CatalogTxn::begin(&mut ExecCatalogStore, &cx.se.env)` (re-verifies the catalog version);
//! 3. runs the caller's closure with the `CatalogTxn` (the closure performs one or more catalog
//!    operations; it may call `ddl.env()`/`ddl.snapshot()` to see its own earlier changes);
//! 4. `finish_statement(stamp)` with `stamp = random u64 XOR txn id` (unique per call);
//! 5. `cx.set_catalog_snapshot(res.snapshot)` (so later steps and statements see the change);
//! 6. forwards `outcome.notices` to the client (`cx.notice`);
//! 7. refuses a dropped table that has pending trigger events (55006);
//! and returns the closure's value plus the [`DdlOutcome`]. The caller then performs the data-level
//! `outcome.follow_ups` with `ddl_followup::run_followups`.
//! On any error nothing is cleaned up here: the surrounding transaction discards the statement's
//! writes (implicit txn) or becomes failed (explicit txn).
use pgarbor_catalog::row_versions::RowVersion;
use pgarbor_catalog::{CatalogTxn, DdlOutcome, FollowUp};
use std::ops::Bound;

use pgarbor_common::{KvIter, KvRead, Result};

use crate::after::check_not_in_use;
use crate::context::ExecContext;
use crate::txn::{ExecCatalogStore, ExecTxn};

/// The latest committed catalog merged with this transaction's own writes, not the statement's
/// snapshot. Used after a [`crate::error::catalog_retry`] to see what the lock holder committed.
pub(crate) struct LatestCatalog<'a> {
    pub(crate) txn: &'a dyn ExecTxn,
}

impl KvRead for LatestCatalog<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let rows = self.txn.latest_scan_vec(Bound::Included(key), Bound::Included(key), 1)?;
        Ok(rows.into_iter().next().map(|(_, value)| value))
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        let rows = self.txn.latest_scan_vec(lower, upper, usize::MAX)?;
        Ok(Box::new(rows.into_iter().map(Ok)))
    }
}

use pgarbor_catalog::ddl::role::MD5_PASSWORD_WARNING;

/// Unique-per-call stamp for `finish_statement` (module docs, step 4).
pub fn next_stamp(txn_id: u64) -> u64 {
    let r = pgarbor_core::session::random_bytes(8)
        .map(|b| {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[..8]);
            u64::from_le_bytes(a)
        })
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    r ^ txn_id
}

/// [`run_ddl`] for a statement that may write rows of this database before shared ones: it takes both
/// catalog locks before it writes anything, so a concurrent change can still restart it.
pub fn run_shared_ddl<T>(
    cx: &mut ExecContext,
    f: impl FnOnce(&mut CatalogTxn) -> Result<T>,
) -> Result<(T, DdlOutcome)> {
    cx.txn.lock_ddl()?;
    cx.txn.lock_shared_ddl()?;
    run_ddl(cx, f)
}

/// Run one catalog statement (module docs).
pub fn run_ddl<T>(
    cx: &mut ExecContext,
    f: impl FnOnce(&mut CatalogTxn) -> Result<T>,
) -> Result<(T, DdlOutcome)> {
    cx.txn.lock_ddl()?;
    let stamp = next_stamp(cx.txn.txn_id());
    let version = RowVersion { xmin: cx.txn.write_xid(), cid: cx.txn.next_command()? };
    let env = cx.se.env.clone();
    let turn = cx.txn.txn_id().wrapping_add(u64::from(version.cid));
    let tablespaces = crate::tablespace::settings(cx.se.guc, turn);
    let system_table_mods = cx.se.guc.get("allow_system_table_mods").as_deref() == Some("on");
    let (value, res) = {
        let mut store = ExecCatalogStore::new(&mut *cx.txn);
        let mut ddl = CatalogTxn::begin(&mut store, &env)?.written_by(version).with_tablespace_settings(tablespaces);
        ddl = ddl.allowing_system_table_mods(system_table_mods);
        let value = match f(&mut ddl) {
            Ok(v) => v,
            Err(e) => {
                for n in ddl.take_notices() {
                    cx.se.notice(n);
                }
                return Err(e);
            }
        };
        let res = ddl.finish_statement(stamp)?;
        (value, res)
    };
    cx.set_catalog_snapshot(res.snapshot.clone());
    if !res.outcome.dropped.is_empty() {
        crate::event_trigger::note_drop();
    }
    crate::event_trigger::record_ddl(&env, &res.outcome)?;
    // The catalog raises the MD5 deprecation warning without seeing settings.
    let md5_warnings = cx.se.guc.get("md5_password_warnings").as_deref() != Some("off");
    for n in &res.outcome.notices {
        if !md5_warnings && n.message == MD5_PASSWORD_WARNING {
            continue;
        }
        cx.notice(n.clone());
    }
    for f in &res.outcome.follow_ups {
        if let FollowUp::DropRelationData { relation } = f {
            check_not_in_use(cx, env.snapshot(), *relation, "DROP TABLE")?;
        }
    }
    Ok((value, res.outcome))
}
