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

use crate::context::{ExecContext, GucAccess};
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

/// PG 18.7 vacuum cutoff settings (`vacuum_get_cutoffs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct VacuumCutoffs {
    pub freeze_min_age: u64,
    pub freeze_table_age: u64,
    pub failsafe_age: u64,
    pub multixact_freeze_min_age: u64,
    pub multixact_freeze_table_age: u64,
    pub multixact_failsafe_age: u64,
    pub max_eager_freeze_failure_rate: f64,
}

/// Compute PG 18.7 vacuum cutoffs from session GUCs, capped against the autovacuum max ages.
fn compute_cutoffs(guc: &dyn GucAccess, force_freeze: bool) -> VacuumCutoffs {
    let guc_u64 = |name: &str| guc.get(name).and_then(|t| t.parse::<u64>().ok());
    let av_freeze_max = guc_u64("autovacuum_freeze_max_age").unwrap_or(200_000_000);
    let av_mx_freeze_max = guc_u64("autovacuum_multixact_freeze_max_age").unwrap_or(400_000_000);
    // PG `vacuum_get_cutoffs`: half of `autovacuum_freeze_max_age` at the most, or a vacuum forced by a
    // table's age would not make it young enough.
    let freeze_min_age = if force_freeze {
        0
    } else {
        guc_u64("vacuum_freeze_min_age").unwrap_or(50_000_000).min(av_freeze_max / 2)
    };
    let freeze_table_age =
        guc_u64("vacuum_freeze_table_age").unwrap_or(150_000_000).min(av_freeze_max.saturating_mul(95) / 100);
    let failsafe_age = guc_u64("vacuum_failsafe_age").unwrap_or(1_600_000_000);
    let multixact_freeze_min_age =
        guc_u64("vacuum_multixact_freeze_min_age").unwrap_or(5_000_000).min(av_mx_freeze_max / 2);
    let multixact_freeze_table_age = guc_u64("vacuum_multixact_freeze_table_age")
        .unwrap_or(150_000_000)
        .min(av_mx_freeze_max.saturating_mul(95) / 100);
    let multixact_failsafe_age = guc_u64("vacuum_multixact_failsafe_age").unwrap_or(1_600_000_000);
    let max_eager_freeze_failure_rate = guc
        .get("vacuum_max_eager_freeze_failure_rate")
        .and_then(|t| t.trim().parse::<f64>().ok())
        .filter(|r| r.is_finite())
        .map_or(0.03, |r| r.clamp(0.0, 1.0));
    VacuumCutoffs {
        freeze_min_age,
        freeze_table_age,
        failsafe_age,
        multixact_freeze_min_age,
        multixact_freeze_table_age,
        multixact_failsafe_age,
        max_eager_freeze_failure_rate,
    }
}

/// PG 18.7 cap on all-visible pages that VACUUM may eagerly scan and fail to freeze.
pub(super) fn eager_freeze_failure_cap(rate: f64, rel_pages: u64) -> u64 {
    if !rate.is_finite() || rate <= 0.0 {
        return 0;
    }
    let prod = ((rel_pages as f64) * rate.clamp(0.0, 1.0)).floor();
    if !prod.is_finite() {
        if prod.is_sign_positive() { u64::MAX } else { 0 }
    } else if prod <= 0.0 {
        0
    } else if prod >= u64::MAX as f64 {
        u64::MAX
    } else {
        prod as u64
    }
}

/// Apply the wraparound failsafe: when `rel_age` exceeds a positive `failsafe_age`, freeze aggressively.
fn effective_freeze_min_age(cutoffs: VacuumCutoffs, rel_age: u64) -> u64 {
    if cutoffs.failsafe_age > 0 && rel_age > cutoffs.failsafe_age {
        0
    } else {
        cutoffs.freeze_min_age
    }
}

/// What VACUUM records for the table `td` whose rows it has just read.
pub(super) fn table(cx: &mut ExecContext, v: &BoundVacuum, td: &TableDesc) -> Result<Frozen> {
    // PG `OldestXmin`: nothing is frozen at or past the oldest transaction a session, a prepared one
    // included, still counts as running.
    let oldest_running = heap_space::removable_before(cx, td.oid);
    let next_xid = cx.txn.next_txn_id();
    let oldest = cx.txn.oldest_xid();
    let snap = cx.se.env.snapshot().clone();
    let before = snap.relation(td.oid).map_or(oldest, |r| snap.relfrozenxid(r, oldest));
    let cutoffs = compute_cutoffs(cx.se.guc, v.freeze);
    // PGArbor has no visibility-map skipping or multixact wraparound tracker yet; these cutoffs
    // are computed from the PG 18.7 GUCs so future eager-freeze and multixact passes share them.
    let _ = (
        cutoffs.freeze_table_age,
        cutoffs.multixact_freeze_min_age,
        cutoffs.multixact_freeze_table_age,
        cutoffs.multixact_failsafe_age,
        cutoffs.max_eager_freeze_failure_rate,
        eager_freeze_failure_cap(cutoffs.max_eager_freeze_failure_rate, 0),
    );
    let rel_age = next_xid.saturating_sub(before);
    let limit = next_xid
        .saturating_sub(effective_freeze_min_age(cutoffs, rel_age))
        .max(FIRST_NORMAL_XID)
        .min(oldest_running);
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
    let mut whole = v.targets.is_empty() && !v.only_database_stats && compute_cutoffs(cx.se.guc, v.freeze).freeze_min_age == 0;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::NoGuc;
    use pgarbor_catalog::session::SettingRow;

    struct TestGuc(&'static [(&'static str, &'static str)]);

    impl GucAccess for TestGuc {
        fn get(&self, name: &str) -> Option<String> {
            self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| (*v).to_string())
        }
        fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
            NoGuc.set(name, value, is_local)
        }
        fn check_setting(&self, name: &str, value: &str) -> Result<()> {
            NoGuc.check_setting(name, value)
        }
        fn check_reset(&self, name: &str) -> Result<()> {
            NoGuc.check_reset(name)
        }
        fn check_parameter_name(&self, name: &str) -> Result<()> {
            NoGuc.check_parameter_name(name)
        }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            NoGuc.settings()
        }
    }

    #[test]
    fn defaults_and_force_freeze() {
        assert_eq!(
            compute_cutoffs(&NoGuc, false),
            VacuumCutoffs {
                freeze_min_age: 50_000_000,
                freeze_table_age: 150_000_000,
                failsafe_age: 1_600_000_000,
                multixact_freeze_min_age: 5_000_000,
                multixact_freeze_table_age: 150_000_000,
                multixact_failsafe_age: 1_600_000_000,
                max_eager_freeze_failure_rate: 0.03,
            }
        );
        let forced = compute_cutoffs(&NoGuc, true);
        assert_eq!(forced.freeze_min_age, 0);
        assert_eq!(forced.freeze_table_age, 150_000_000);
        assert_eq!(forced.failsafe_age, 1_600_000_000);
    }

    #[test]
    fn autovacuum_freeze_max_age_caps_and_fallback() {
        let guc = TestGuc(&[
            ("autovacuum_freeze_max_age", "100000000"),
            ("vacuum_freeze_min_age", "80000000"),
            ("vacuum_freeze_table_age", "120000000"),
            ("vacuum_failsafe_age", "not_a_number"),
        ]);
        let cutoffs = compute_cutoffs(&guc, false);
        assert_eq!(cutoffs.freeze_min_age, 50_000_000);
        assert_eq!(cutoffs.freeze_table_age, 95_000_000);
        assert_eq!(cutoffs.failsafe_age, 1_600_000_000);

        let uncapped = TestGuc(&[
            ("VACUUM_FREEZE_MIN_AGE", "10000000"),
            ("vacuum_freeze_table_age", "80000000"),
            ("autovacuum_freeze_max_age", "200000000"),
        ]);
        let c = compute_cutoffs(&uncapped, false);
        assert_eq!(c.freeze_min_age, 10_000_000);
        assert_eq!(c.freeze_table_age, 80_000_000);
    }

    #[test]
    fn multixact_cutoffs_and_capping() {
        let capped = TestGuc(&[
            ("autovacuum_multixact_freeze_max_age", "20000000"),
            ("vacuum_multixact_freeze_min_age", "15000000"),
            ("vacuum_multixact_freeze_table_age", "50000000"),
            ("vacuum_multixact_failsafe_age", "900000000"),
        ]);
        let c = compute_cutoffs(&capped, false);
        assert_eq!(c.multixact_freeze_min_age, 10_000_000);
        assert_eq!(c.multixact_freeze_table_age, 19_000_000);
        assert_eq!(c.multixact_failsafe_age, 900_000_000);

        let uncapped = TestGuc(&[
            ("vacuum_multixact_freeze_min_age", "2000000"),
            ("vacuum_multixact_freeze_table_age", "100000000"),
            ("autovacuum_multixact_freeze_max_age", "400000000"),
        ]);
        let c = compute_cutoffs(&uncapped, false);
        assert_eq!(c.multixact_freeze_min_age, 2_000_000);
        assert_eq!(c.multixact_freeze_table_age, 100_000_000);
    }

    #[test]
    fn failsafe_triggers_when_rel_age_exceeds_threshold() {
        let guc = TestGuc(&[
            ("vacuum_freeze_min_age", "50000000"),
            ("vacuum_failsafe_age", "1000000000"),
        ]);
        let c = compute_cutoffs(&guc, false);
        assert_eq!(effective_freeze_min_age(c, 999_999_999), 50_000_000);
        assert_eq!(effective_freeze_min_age(c, 1_000_000_000), 50_000_000);
        assert_eq!(effective_freeze_min_age(c, 1_000_000_001), 0);

        let disabled = TestGuc(&[
            ("vacuum_freeze_min_age", "50000000"),
            ("vacuum_failsafe_age", "0"),
        ]);
        let cd = compute_cutoffs(&disabled, false);
        assert_eq!(effective_freeze_min_age(cd, u64::MAX), 50_000_000);
    }

    #[test]
    fn eager_freeze_failure_rate_and_cap() {
        assert_eq!(compute_cutoffs(&NoGuc, false).max_eager_freeze_failure_rate, 0.03);
        let low = TestGuc(&[("vacuum_max_eager_freeze_failure_rate", "-0.5")]);
        assert_eq!(compute_cutoffs(&low, false).max_eager_freeze_failure_rate, 0.0);
        let high = TestGuc(&[("vacuum_max_eager_freeze_failure_rate", "2.5")]);
        assert_eq!(compute_cutoffs(&high, false).max_eager_freeze_failure_rate, 1.0);
        let nan = TestGuc(&[("vacuum_max_eager_freeze_failure_rate", "NaN")]);
        assert_eq!(compute_cutoffs(&nan, false).max_eager_freeze_failure_rate, 0.03);
        let inf = TestGuc(&[("vacuum_max_eager_freeze_failure_rate", "inf")]);
        assert_eq!(compute_cutoffs(&inf, false).max_eager_freeze_failure_rate, 0.03);

        assert_eq!(eager_freeze_failure_cap(0.0, 1_000), 0);
        assert_eq!(eager_freeze_failure_cap(0.03, 1_000), 30);
        assert_eq!(eager_freeze_failure_cap(0.03, 99), 2);
        assert_eq!(eager_freeze_failure_cap(1.0, 1_000), 1_000);
        assert_eq!(eager_freeze_failure_cap(f64::NAN, 1_000), 0);
        assert_eq!(eager_freeze_failure_cap(f64::INFINITY, 1_000), 0);
        assert_eq!(eager_freeze_failure_cap(-0.1, 1_000), 0);
        assert_eq!(eager_freeze_failure_cap(1.0, u64::MAX), u64::MAX);
        assert_eq!(eager_freeze_failure_cap(2.0, u64::MAX), u64::MAX);
        assert_eq!(eager_freeze_failure_cap(0.5, u64::MAX), 9_223_372_036_854_775_808);
    }
}
