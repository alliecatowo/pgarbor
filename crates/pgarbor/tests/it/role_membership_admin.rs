//! PostgreSQL 18.7 (values from the 18.7 server): a role that does not inherit the privileges of a role
//! with ADMIN OPTION on a third role is refused, with a permission error, when it grants or alters that
//! role's members. It is not told "no possible grantors", which is an internal error.
use crate::support;
use pgarbor::{Database, Session};
use support::{execute, session};

/// The SQLSTATE, message and detail of the statement that must fail.
fn refused(s: &mut Session, sql: &str) -> (String, String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone(), e.detail.clone().unwrap_or_default())
}

#[test]
fn membership_changes_need_admin_privileges_not_a_grantor() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE ROLE u1; CREATE ROLE u2; CREATE ROLE u3; CREATE ROLE u5; \
         GRANT u1 TO u2 WITH ADMIN OPTION; GRANT u2 TO u3 WITH INHERIT FALSE; SET ROLE u3",
    );
    let grant = refused(&mut s, "GRANT u1 TO u5");
    assert_eq!(
        grant,
        (
            "42501".to_string(),
            "permission denied to grant role \"u1\"".to_string(),
            "Only roles with the ADMIN option on role \"u1\" may grant this role.".to_string(),
        )
    );
    let alter = refused(&mut s, "ALTER GROUP u1 ADD USER u5");
    assert_eq!(
        alter,
        (
            "42501".to_string(),
            "permission denied to alter role".to_string(),
            "Only roles with the ADMIN option on role \"u1\" may add or drop members.".to_string(),
        )
    );
}
