use super::*;
use crate::model::AclItem;
use crate::session::NullSessionInfo;
use pgarbor_types::IoConfig;

/// Text of a named column of a row (non-text values are shown in Debug form).
fn cell_text(rel: Oid, row: &Row, name: &str) -> String {
    let idx = col_index(rel, name).expect("column exists");
    match &row[idx] {
        Datum::Text(s) => s.clone(),
        other => format!("{other:?}"),
    }
}

#[test]
fn name_concat_oid_truncates_name_only() {
    assert_eq!(name_concat_oid("abc", 16384), "abc_16384");
    let long = "x".repeat(80);
    let s = name_concat_oid(&long, 16384);
    assert_eq!(s.len(), 63);
    assert!(s.ends_with("_16384"));
}

#[test]
fn explode_orders_by_privilege_and_flags_grant_option() {
    let acl = vec![AclItem {
        grantee: 0,
        grantor: 10,
        privileges: acl_mode::SELECT | acl_mode::INSERT,
        grant_options: acl_mode::SELECT,
    }];
    let grants = explode(&acl, TABLE_PRIVS);
    let names: Vec<&str> = grants.iter().map(|g| g.privilege).collect();
    assert_eq!(names, vec!["INSERT", "SELECT"]);
    let flags: Vec<bool> = grants.iter().map(|g| g.grantable).collect();
    assert_eq!(flags, vec![false, true]);
}

#[test]
fn role_filter_matches_grantor_or_grantee() {
    let set: HashSet<Oid> = [10].into_iter().collect();
    assert!(keep(None, 99, PUBLIC));
    assert!(keep(Some(&set), 10, PUBLIC));
    assert!(keep(Some(&set), 99, 10));
    assert!(!keep(Some(&set), 99, PUBLIC));
    assert!(!keep(Some(&set), 99, 98));
}

/// The default ACL of a builtin table is the owner's seven table privileges, all grantable,
/// with WITH HIERARCHY only for SELECT.
#[test]
fn builtin_table_acl_yields_owner_rows_and_public_select() {
    let (_kv, env) = crate::testing::bootstrapped().expect("bootstrap");
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let rows = crate::vrel::scan(&ctx, relid::IS_TABLE_PRIVILEGES, &ScanRequest::all()).expect("scan");
    let mine: Vec<&Row> = rows
        .iter()
        .filter(|r| {
            cell_text(relid::IS_TABLE_PRIVILEGES, r, "table_schema") == "pg_catalog"
                && cell_text(relid::IS_TABLE_PRIVILEGES, r, "table_name") == "pg_class"
        })
        .collect();
    let shown: Vec<String> = mine
        .iter()
        .map(|r| {
            ["grantor", "grantee", "privilege_type", "is_grantable", "with_hierarchy"]
                .map(|column| cell_text(relid::IS_TABLE_PRIVILEGES, r, column))
                .join("|")
        })
        .collect();
    // PostgreSQL 18.6 for pg_catalog.pg_class.
    assert_eq!(
        shown,
        [
            "postgres|postgres|INSERT|YES|NO",
            "postgres|postgres|SELECT|YES|YES",
            "postgres|postgres|UPDATE|YES|NO",
            "postgres|postgres|DELETE|YES|NO",
            "postgres|postgres|TRUNCATE|YES|NO",
            "postgres|postgres|REFERENCES|YES|NO",
            "postgres|postgres|TRIGGER|YES|NO",
            "postgres|PUBLIC|SELECT|NO|YES",
        ]
    );
}

/// Every builtin procedure grants EXECUTE to PUBLIC, not grantable, unless initdb revoked it.
#[test]
fn routine_privileges_show_public_execute_on_every_builtin_function() {
    let (_kv, env) = crate::testing::bootstrapped().expect("bootstrap");
    // PostgreSQL 18.6 has 66 built-in routines whose initial proacl has no PUBLIC entry.
    let listed = PROCS.iter().filter(|p| env.snapshot().namespace(p.namespace).is_some()).count();
    let expected = listed - 66;
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &session, io_config: &io };
    let rows = crate::vrel::scan(&ctx, relid::IS_ROUTINE_PRIVILEGES, &ScanRequest::all()).expect("scan");
    let public = rows
        .iter()
        .filter(|r| {
            cell_text(relid::IS_ROUTINE_PRIVILEGES, r, "grantee") == "PUBLIC"
                && cell_text(relid::IS_ROUTINE_PRIVILEGES, r, "privilege_type") == "EXECUTE"
                && cell_text(relid::IS_ROUTINE_PRIVILEGES, r, "is_grantable") == "NO"
        })
        .count();
    assert_eq!(public, expected);
}
