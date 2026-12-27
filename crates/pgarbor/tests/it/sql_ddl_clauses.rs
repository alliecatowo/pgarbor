//! DDL clauses that the parser carries to the binder through markers.
use crate::support;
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

#[test]
fn alter_type_reaches_range_types_and_refuses_a_multirange_owner() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE bob");
    execute(&mut s, "CREATE TYPE fr AS RANGE (subtype = float8)");
    execute(&mut s, "ALTER TYPE fr OWNER TO bob");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_type WHERE typname LIKE '%fr%' AND typowner = 'bob'::regrole"),
        vec![vec![Datum::Int8(4)]]
    );
    let out = s.simple_query_raw("ALTER TYPE fr_multirange OWNER TO bob");
    let error = out.error.expect("multirange owner");
    assert_eq!(error.message, "cannot alter multirange type fr_multirange");
    execute(&mut s, "CREATE SCHEMA s1");
    execute(&mut s, "ALTER TYPE fr RENAME TO fr2");
    execute(&mut s, "ALTER TYPE fr2 SET SCHEMA s1");
    // As in PostgreSQL, the constructor functions keep their name and schema.
    assert_eq!(rows(&mut s, "SELECT fr(1, 2)::text"), vec![vec![Datum::Text("[1,2)".into())]]);
}
