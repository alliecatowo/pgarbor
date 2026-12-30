//! Tests for updating options on built-in role memberships (CAT-10).
use super::*;
use crate::acl::RoleGraph;
use crate::builtin::{self, relid};
use crate::snapshot::CatalogSnapshot;
use crate::testing;
use crate::vrel::{Row, ScanContext, ScanRequest};
use crate::{CatalogEnv, NullSessionInfo};
use pgarbor_types::{Datum, IoConfig};

const PG_MONITOR: Oid = 3373;
const PG_READ_ALL_SETTINGS: Oid = 3374;
const PG_READ_ALL_STATS: Oid = 3375;
const STATS_MEMBERSHIP_OID: Oid = 10309;

fn scan_rel(env: &CatalogEnv, oid: Oid) -> Result<Vec<Row>> {
    let session = NullSessionInfo;
    let cfg = IoConfig::default();
    let ctx = ScanContext { env, session: &session, io_config: &cfg };
    crate::vrel::scan(&ctx, oid, &ScanRequest::all())
}

fn membership_row(rows: &[Row], oid: Oid) -> Vec<&Row> {
    rows.iter().filter(|r| matches!(r.first(), Some(Datum::Oid(o)) if *o == oid)).collect()
}

fn row_flags(row: &Row) -> (bool, bool, bool) {
    let b = |i: usize| matches!(row.get(i), Some(Datum::Bool(true)));
    (b(4), b(5), b(6))
}

#[test]
fn grant_and_revoke_options_on_builtin_membership_persist_without_duplicates() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let builtin_count = builtin::AUTH_MEMBERS.rows.len();

    // Before modification: RoleGraph sees default builtin inherit=true, set=true.
    let g0 = RoleGraph::build(env.snapshot(), builtin::POSTGRES_DATABASE)?;
    assert!(g0.has_privs_of_role(PG_MONITOR, PG_READ_ALL_STATS)?);
    assert!(g0.has_privs_of_role(PG_MONITOR, PG_READ_ALL_SETTINGS)?);

    // Revoking the builtin membership itself remains honest 0A000 (CAT-10).
    let spec = MembershipSpec {
        role: PG_READ_ALL_STATS,
        member: PG_MONITOR,
        grantor: 0,
        admin_option: None,
        inherit_option: None,
        set_option: None,
    };
    let e = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false)).expect_err("builtin revoke");
    assert_eq!(e.sqlstate.code(), "0A000");

    // GRANT pg_read_all_stats TO pg_monitor WITH ADMIN OPTION, INHERIT FALSE.
    let grant = MembershipSpec {
        role: PG_READ_ALL_STATS,
        member: PG_MONITOR,
        grantor: 0,
        admin_option: Some(true),
        inherit_option: Some(false),
        set_option: None,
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
        let app_hits: Vec<_> = applicable
            .iter()
            .filter(|r| {
                matches!(r.first(), Some(Datum::Text(g)) if g == "pg_monitor")
                    && matches!(r.get(1), Some(Datum::Text(n)) if n == "pg_read_all_stats")
            })
            .collect();
        assert_eq!(app_hits.len(), 1, "no duplicate applicable_roles edge");
        assert!(matches!(app_hits[0].get(2), Some(Datum::Text(s)) if s == "YES"));
    }

    // Revoking the whole builtin membership STILL returns honest 0A000 after materialization.
    let e = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, None, false)).expect_err("materialized builtin revoke");
    assert_eq!(e.sqlstate.code(), "0A000");

    // REVOKE ADMIN OPTION FOR pg_read_all_stats FROM pg_monitor updates the materialized row.
    let (_, env) = testing::run(&mut kv, &env, |t| t.revoke_role(&spec, Some(MembershipOption::Admin), false))?;
    let reloaded = env.with_snapshot(CatalogSnapshot::load(&kv)?);
    let rows = scan_rel(&reloaded, relid::PG_AUTH_MEMBERS)?;
    assert_eq!(rows.len(), builtin_count);
    let matched = membership_row(&rows, STATS_MEMBERSHIP_OID);
    assert_eq!(matched.len(), 1);
    assert_eq!(row_flags(matched[0]), (false, false, true));

    let applicable = scan_rel(&reloaded, relid::IS_APPLICABLE_ROLES)?;
    let app_hits: Vec<_> = applicable
        .iter()
        .filter(|r| {
            matches!(r.first(), Some(Datum::Text(g)) if g == "pg_monitor")
                && matches!(r.get(1), Some(Datum::Text(n)) if n == "pg_read_all_stats")
        })
        .collect();
    assert_eq!(app_hits.len(), 1);
    assert!(matches!(app_hits[0].get(2), Some(Datum::Text(s)) if s == "NO"));
    Ok(())
}
