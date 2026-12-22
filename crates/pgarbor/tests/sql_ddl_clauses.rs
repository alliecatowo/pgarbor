//! DDL clauses that the parser carries to the binder through markers.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn type_change_collation_with_using_and_promoted_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    execute(&mut s, "INSERT INTO t VALUES (1, 2)");
    execute(&mut s, "ALTER TABLE t ALTER COLUMN a TYPE text COLLATE \"C\" USING a::text || 'x', ADD c int");
    assert_eq!(rows(&mut s, "SELECT a FROM t"), vec![vec![Datum::Text("1x".into())]]);

    execute(&mut s, "CREATE UNIQUE INDEX t_b ON t (b)");
    execute(&mut s, "ALTER TABLE t ADD CONSTRAINT t_key UNIQUE USING INDEX t_b");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_constraint WHERE conname = 't_key' AND conindid = 't_key'::regclass"),
        vec![vec![Datum::Int8(1)]]
    );
}

#[test]
fn operator_family_holds_an_operator_in_one_slot_per_purpose() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE OPERATOR FAMILY fam USING btree");
    execute(&mut s, "ALTER OPERATOR FAMILY fam USING btree ADD OPERATOR 1 < (int4, int4)");
    for sql in [
        "ALTER OPERATOR FAMILY fam USING btree ADD OPERATOR 2 < (int4, int4)",
        "ALTER OPERATOR FAMILY fam USING btree ADD OPERATOR 1 < (int8, int8), OPERATOR 2 < (int8, int8)",
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!(e.sqlstate.code(), "23505", "{sql}");
        assert_eq!(e.message, "duplicate key value violates unique constraint \"pg_amop_opr_fam_index\"");
    }
    let count = "SELECT count(*) FROM pg_amop o JOIN pg_opfamily f ON f.oid = o.amopfamily WHERE f.opfname = 'fam'";
    assert_eq!(rows(&mut s, count), vec![vec![Datum::Int8(1)]]);
}
