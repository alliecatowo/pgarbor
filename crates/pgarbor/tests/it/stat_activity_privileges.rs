//! PostgreSQL 18.6 shows another role's session only to a role with its privileges or those of
//! `pg_read_all_stats`: the query is `<insufficient privilege>` and most other columns are NULL.

use crate::support;

use pgarbor::Database;
use support::{rows, session};

#[test]
fn another_roles_query_is_hidden() {
    let db = Database::in_memory().expect("create");
    let mut owner = session(&db, "main");
    owner.simple_query("set compute_query_id = on").expect("set");
    owner.simple_query("create role viewer login").expect("role");
    owner.simple_query("select 'secret_text'").expect("query");
    let mut viewer = session(&db, "main");
    viewer.simple_query("set role viewer").expect("set role");
    let other = format!(
        "query = '<insufficient privilege>' and query_id is null and state is null and backend_start is null and usename is not null"
    );
    for source in ["pg_stat_activity", "(select s.*, r.rolname as usename from pg_stat_get_activity(null) s join pg_roles r on r.oid = s.usesysid) a"] {
        // Background processes belong to no role and no database.
        let sql = format!("select {other} from {source} where pid <> pg_backend_pid() and datid is not null");
        assert_eq!(rows(&mut viewer, &sql), rows(&mut viewer, "select true"), "{source}");
    }
    // PG shows the launcher to everybody, hidden like any other process of another role.
    let launcher = "select query = '<insufficient privilege>' and backend_type is null and state is null \
                    and backend_start is null and datname is null from pg_stat_activity where usesysid is null";
    assert_eq!(rows(&mut viewer, launcher), rows(&mut viewer, "select true"));
    owner.simple_query("grant pg_read_all_stats to viewer").expect("grant");
    let seen = "select count(*) from pg_stat_activity where pid <> pg_backend_pid() \
                and datid is not null and query <> '<insufficient privilege>'";
    assert_eq!(rows(&mut viewer, seen), rows(&mut viewer, "select 1::bigint"));
}
