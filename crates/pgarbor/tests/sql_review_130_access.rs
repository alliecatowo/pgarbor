//! Restricted catalogs, TABLESAMPLE subplans in EXPLAIN, and RETURNING row aliases in rules.

mod support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn restricted_catalogs_need_the_privilege() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(4242, 'secret')");
    execute(&mut s, "CREATE ROLE reader");
    execute(&mut s, "SET ROLE reader");
    for name in ["pg_largeobject", "pg_authid"] {
        let sql = format!("SELECT count(*) FROM {name}");
        let error = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((error.sqlstate.code(), error.message), ("42501", format!("permission denied for table {name}")));
    }
}

#[test]
fn explain_shows_the_subplan_of_a_sampling_argument() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t TABLESAMPLE bernoulli((SELECT 50))");
    assert!(plan.iter().flatten().any(|d| matches!(d, Datum::Text(t) if t.contains("InitPlan 1"))), "{plan:?}");
}

#[test]
fn a_rule_keeps_its_returning_row_alias() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int, a int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 1)");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM t");
    execute(
        &mut s,
        "CREATE RULE r AS ON UPDATE TO v DO INSTEAD UPDATE t SET a = NEW.a WHERE id = OLD.id \
         RETURNING WITH (NEW AS after_row) after_row.id, after_row.a",
    );
    let got = rows(&mut s, "UPDATE v SET a = 5 WHERE id = 1 RETURNING *");
    assert_eq!(got, vec![vec![Datum::Int4(1), Datum::Int4(5)]]);
}
