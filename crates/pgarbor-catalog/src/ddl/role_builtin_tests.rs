//! Tests for updating and revoking built-in role memberships (CAT-10).
use super::*;
use crate::acl::RoleGraph;
use crate::builtin::{self, relid};
use crate::snapshot::CatalogSnapshot;
use crate::testing;
use crate::vrel::{Row, ScanContext, ScanRequest};
use crate::{CatalogEnv, NullSessionInfo, SearchPath};
use pgarbor_types::{Datum, IoConfig};

const PG_MONITOR: Oid = 3373;
const PG_READ_ALL_SETTINGS: Oid = 3374;
const PG_READ_ALL_STATS: Oid = 3375;
const PG_STAT_SCAN_TABLES: Oid = 3377;
const SETTINGS_MEMBERSHIP_OID: Oid = 10308;
const STATS_MEMBERSHIP_OID: Oid = 10309;
const SCAN_MEMBERSHIP_OID: Oid = 10310;

fn scan_rel(env: &CatalogEnv, oid: Oid) -> Result<Vec<Row>> {
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env, session: &session, io_config: &cfg };
    crate::vrel::scan(&ctx, oid, &ScanRequest::all())
}

fn membership_row(rows: &[Row], oid: Oid) -> Vec<&Row> {
    rows.iter().filter(|r| matches!(r.first(), Some(Datum::Oid(o)) if *o == oid)).collect()
}

fn edge_rows(rows: &[Row], role: Oid, member: Oid) -> Vec<&Row> {
    rows.iter()
        .filter(|r| {
            matches!(r.get(1), Some(Datum::Oid(o)) if *o == role)
                && matches!(r.get(2), Some(Datum::Oid(m)) if *m == member)
        })
        .collect()
}

fn applicable_hits<'a>(rows: &'a [Row], grantee: &str, role: &str) -> Vec<&'a Row> {
    rows.iter()
        .filter(|r| {
            matches!(r.first(), Some(Datum::Text(g)) if g == grantee)
                && matches!(r.get(1), Some(Datum::Text(n)) if n == role)
        })
        .collect()
}

fn row_flags(row: &Row) -> (bool, bool, bool) {
    let b = |i: usize| matches!(row.get(i), Some(Datum::Bool(true)));
    (b(4), b(5), b(6))
}

fn stats_spec() -> MembershipSpec {
    MembershipSpec {
        role: PG_READ_ALL_STATS,
        member: PG_MONITOR,
        grantor: 0,
        admin_option: None,
        inherit_option: None,
        set_option: None,
    }
}

fn group_has_member(rows: &[Row], group_name: &str, member: Oid) -> bool {
    let name_col = builtin::system_rel(relid::PG_GROUP).unwrap().columns.iter().position(|c| c.name == "groname").unwrap();
    let list_col = builtin::system_rel(relid::PG_GROUP).unwrap().columns.iter().position(|c| c.name == "grolist").unwrap();
    let group = rows.iter().find(|r| matches!(r.get(name_col), Some(Datum::Text(s)) if s == group_name)).unwrap();
    matches!(&group[list_col], Datum::Array(a) if a.items.iter().any(|x| matches!(x, Datum::Oid(o) if *o == member)))
}

#[test]
fn grant_and_revoke_options_then_full_revoke_on_builtin_membership() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let builtin_count = builtin::AUTH_MEMBERS.rows.len();
    let spec = stats_spec();

    // Before modification: RoleGraph sees default builtin inherit=true, set=true.
    let g0 = RoleGraph::build(env.snapshot(), builtin::POSTGRES_DATABASE)?;
    assert!(g0.has_privs_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
    assert!(g0.has_privs_of_role(PG_MONITOR, PG_READ_ALL_SETTINGS)?);

    // GRANT pg_read_all_stats TO pg_monitor WITH ADMIN OPTION, INHERIT FALSE.
    let grant = MembershipSpec {
        admin_option: Some(true),
        inherit_option: Some(false),
        ..spec
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.grant_role(&grant))?;

    // Check live snapshot + pg_auth_members + RoleGraph + information_schema.applicable_roles.
    for cur in [&env, &env.with_snapshot(CatalogSnapshot::load(&kv)?)] {
        let rows = scan_rel(cur, relid::PG_AUTH_MEMBERS)?;
        assert_eq!(rows.len(), builtin_count, "no duplicate pg_auth_members row");
        let matched = membership_row(&rows, STATS_MEMBERSHIP_OID);
        assert_eq!(matched.len(), 1);
        assert_eq!(row_flags(matched[0]), (true, false, true));

        let g = RoleGraph::build(cur.snapshot(), builtin::POSTGRES_DATABASE)?;
        assert!(!g.has_privs_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(g.is_member_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(g.can_set_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(g.has_privs_of_role(PG_MONITOR, PG_READ_ALL_SETTINGS)?);

        let applicable = scan_rel(cur, relid::IS_APPLICABLE_ROLES)?;
        let app_hits = applicable_hits(&applicable, "pg_monitor", "pg_read_all_stats");
        assert_eq!(app_hits.len(), 1, "no duplicate applicable_roles edge");
        assert!(matches!(app_hits[0].get(2), Some(Datum::Text(s)) if s == "YES"));
    }

    // REVOKE ADMIN OPTION FOR pg_read_all_stats FROM pg_monitor updates the materialized row.
    let (_, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, Some(MembershipOption::Admin), false))?;
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    let rows = scan_rel(&reloaded, relid::PG_AUTH_MEMBERS)?;
    assert_eq!(rows.len(), builtin_count);
    let matched = membership_row(&rows, STATS_MEMBERSHIP_OID);
    assert_eq!(matched.len(), 1);
    assert_eq!(row_flags(matched[0]), (false, false, true));

    let applicable = scan_rel(&reloaded, relid::IS_APPLICABLE_ROLES)?;
    let app_hits = applicable_hits(&applicable, "pg_monitor", "pg_read_all_stats");
    assert_eq!(app_hits.len(), 1);
    assert!(matches!(app_hits[0].get(2), Some(Datum::Text(s)) if s == "NO"));

    // Full REVOKE deletes the materialized override AND tombstones the builtin row so it cannot resurrect.
    let (res, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false))?;
    assert!(res.outcome.notices.is_empty());
    for cur in [&env, &env.with_snapshot(CatalogSnapshot::load(&kv)?)] {
        assert!(cur.snapshot().data().memberships.get(&STATS_MEMBERSHIP_OID).is_some_and(|m| m.dropped));
        assert!(!cur.snapshot().data().ext.contains_key(&STATS_MEMBERSHIP_OID));
        let mems = memberships(cur.snapshot().data());
        assert_eq!(mems.len(), builtin_count - 1);
        assert!(mems.iter().all(|m| m.oid != STATS_MEMBERSHIP_OID));

        let rows = scan_rel(cur, relid::PG_AUTH_MEMBERS)?;
        assert_eq!(rows.len(), builtin_count - 1);
        assert!(membership_row(&rows, STATS_MEMBERSHIP_OID).is_empty());
        assert_eq!(membership_row(&rows, SETTINGS_MEMBERSHIP_OID).len(), 1);
        assert_eq!(membership_row(&rows, SCAN_MEMBERSHIP_OID).len(), 1);

        let g = RoleGraph::build(cur.snapshot(), builtin::POSTGRES_DATABASE)?;
        assert!(!g.is_member_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(g.is_member_of_role(PG_MONITOR, PG_STAT_SCAN_TABLES)?);

        let applicable = scan_rel(cur, relid::IS_APPLICABLE_ROLES)?;
        assert!(applicable_hits(&applicable, "pg_monitor", "pg_read_all_stats").is_empty());
    }
    Ok(())
}

#[test]
fn revoke_unmaterialized_builtin_membership_hides_everywhere_and_warns_twice() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let builtin_count = builtin::AUTH_MEMBERS.rows.len();
    let spec = stats_spec();

    assert!(env.snapshot().data().memberships.is_empty());
    let before = env.snapshot().clone();
    let (res, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false))?;
    assert!(res.outcome.notices.is_empty());
    assert!(crate::invalidation::diff(&before, env.snapshot()).roles);

    for cur in [&env, &env.with_snapshot(CatalogSnapshot::load(&kv)?)] {
        let mems = memberships(cur.snapshot().data());
        assert_eq!(mems.len(), builtin_count - 1);
        assert!(mems.iter().all(|m| m.oid != STATS_MEMBERSHIP_OID));

        let rows = scan_rel(cur, relid::PG_AUTH_MEMBERS)?;
        assert_eq!(rows.len(), builtin_count - 1);
        assert!(edge_rows(&rows, PG_READ_ALL_STATS, PG_MONITOR).is_empty());

        let groups = scan_rel(cur, relid::PG_GROUP)?;
        assert!(!group_has_member(&groups, "pg_read_all_stats", PG_MONITOR));
        assert!(group_has_member(&groups, "pg_read_all_settings", PG_MONITOR));

        let g = RoleGraph::build(cur.snapshot(), builtin::POSTGRES_DATABASE)?;
        assert!(!g.has_privs_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(!g.is_member_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(!g.can_set_role(PG_MONITOR, PG_READ_ALL_STATS)?);
        assert!(g.has_privs_of_role(PG_MONITOR, PG_READ_ALL_SETTINGS)?);
    }

    // Revoking again emits the standard PG warning (01000) rather than an error.
    let (res, _env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false))?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(
        res.outcome.notices[0].message,
        "role \"pg_monitor\" has not been granted membership in role \"pg_read_all_stats\" by role \"postgres\""
    );
    Ok(())
}

#[test]
fn rollback_restores_revoked_builtin_membership() -> Result<()> {
    let (kv, env) = testing::bootstrapped()?;
    let builtin_count = builtin::AUTH_MEMBERS.rows.len();
    let spec = stats_spec();

    // Execute the revoke inside a separate store overlay (simulating an uncommitted/rolled-back txn).
    let mut rolled_back_kv = kv.clone();
    {
        let mut t = CatalogTxn::begin(&mut rolled_back_kv, &env)?;
        t.revoke_role(&spec, None, false)?;
        let mems_in_txn = memberships(t.data());
        assert_eq!(mems_in_txn.len(), builtin_count - 1);
        assert!(mems_in_txn.iter().all(|m| m.oid != STATS_MEMBERSHIP_OID));
        let res = t.finish_statement(1)?;
        let in_txn_env = testing::next_env(&env, &res);
        assert!(edge_rows(&scan_rel(&in_txn_env, relid::PG_AUTH_MEMBERS)?, PG_READ_ALL_STATS, PG_MONITOR).is_empty());
    }
    // Discard the rolled-back overlay; the base store must still expose the original builtin row.
    drop(rolled_back_kv);
    let restored = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    let mems = memberships(restored.snapshot().data());
    assert_eq!(mems.len(), builtin_count);
    assert!(mems.iter().any(|m| m.oid == STATS_MEMBERSHIP_OID));
    let rows = scan_rel(&restored, relid::PG_AUTH_MEMBERS)?;
    assert_eq!(rows.len(), builtin_count);
    assert_eq!(membership_row(&rows, STATS_MEMBERSHIP_OID).len(), 1);
    Ok(())
}

#[test]
fn regrant_after_revoking_builtin_membership_has_no_duplicates() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let builtin_count = builtin::AUTH_MEMBERS.rows.len();
    let spec = stats_spec();

    let (_, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false))?;
    assert_eq!(scan_rel(&env, relid::PG_AUTH_MEMBERS)?.len(), builtin_count - 1);

    // Re-grant creates a fresh normal-OID row (tombstone stays suppressing the original builtin row).
    let (res, env) = testing::run(&mut kv, &env, |t| t.grant_role(&spec))?;
    assert!(res.outcome.notices.is_empty(), "re-grant must not treat tombstoned builtin as existing");
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    for cur in [&env, &reloaded] {
        let mems = memberships(cur.snapshot().data());
        assert_eq!(mems.len(), builtin_count);
        let stats_mems: Vec<_> =
            mems.iter().filter(|m| m.role == PG_READ_ALL_STATS && m.member == PG_MONITOR).collect();
        assert_eq!(stats_mems.len(), 1, "no duplicate membership");
        assert!(stats_mems[0].oid >= FIRST_NORMAL_OID && stats_mems[0].oid != STATS_MEMBERSHIP_OID);
        assert_eq!((stats_mems[0].admin_option, stats_mems[0].inherit_option, stats_mems[0].set_option), (false, true, true));

        let rows = scan_rel(cur, relid::PG_AUTH_MEMBERS)?;
        assert_eq!(rows.len(), builtin_count);
        assert!(membership_row(&rows, STATS_MEMBERSHIP_OID).is_empty());
        assert_eq!(edge_rows(&rows, PG_READ_ALL_STATS, PG_MONITOR).len(), 1);

        let g = RoleGraph::build(cur.snapshot(), builtin::POSTGRES_DATABASE)?;
        assert!(g.has_privs_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
    }

    // Granting again notices and keeps zero duplicates.
    let (res, env) = testing::run(&mut kv, &env, |t| t.grant_role(&spec))?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(scan_rel(&env, relid::PG_AUTH_MEMBERS)?.len(), builtin_count);

    // Revoking the re-granted row removes it without resurrecting the original builtin OID.
    let (_, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false))?;
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    assert_eq!(memberships(reloaded.snapshot().data()).len(), builtin_count - 1);
    assert_eq!(scan_rel(&reloaded, relid::PG_AUTH_MEMBERS)?.len(), builtin_count - 1);
    Ok(())
}

#[test]
fn revoke_materialized_builtin_membership_respects_restrict_and_cascade() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let builtin_count = builtin::AUTH_MEMBERS.rows.len();
    let spec = stats_spec();

    let mut alice = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        alice = t.create_role(&CreateRoleSpec::new("alice"))?;
        t.grant_role(&MembershipSpec { admin_option: Some(true), ..spec })
    })?;
    let monitor_env = env.with_current_user(PG_MONITOR, &SearchPath::default())?;
    let (_, monitor_env) = testing::run(&mut kv, &monitor_env, |t| {
        t.grant_role(&MembershipSpec { role: PG_READ_ALL_STATS, member: alice, grantor: 0, admin_option: None, inherit_option: None, set_option: None })
    })?;
    let env = env.with_snapshot(monitor_env.snapshot().clone());

    let e = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false)).expect_err("dependent grant exists");
    assert_eq!(e.sqlstate.code(), "2BP01");

    let (_, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, true))?;
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    let rows = scan_rel(&reloaded, relid::PG_AUTH_MEMBERS)?;
    assert_eq!(rows.len(), builtin_count - 1);
    assert!(edge_rows(&rows, PG_READ_ALL_STATS, PG_MONITOR).is_empty());
    assert!(edge_rows(&rows, PG_READ_ALL_STATS, alice).is_empty());
    Ok(())
}
