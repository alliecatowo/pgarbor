//! A parameter of a domain type is checked against the domain when it is bound, NULL included, as
//! PostgreSQL 18.7 does in `domain_in` and `domain_recv`.
use crate::support::{execute, seen, session};
use pgarbor::{Database, Datum, Session};

/// Parse, bind with one text parameter and execute `sql`; the SQLSTATE of a failure.
fn run(s: &mut Session, sql: &str, value: Option<&str>) -> Result<(), String> {
    let params = [value.map(|v| v.as_bytes().to_vec())];
    let result = s
        .parse("", sql, &[])
        .and_then(|()| s.bind("", "", &[], &params, &[]))
        .and_then(|()| s.execute("", 0).map(drop));
    s.sync().expect("sync");
    result.map_err(|e| e.sqlstate.code().to_string())
}

#[test]
fn a_bound_parameter_obeys_its_domain() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE DOMAIN d AS int NOT NULL",
        "CREATE DOMAIN e AS d",
        "CREATE DOMAIN c AS int CHECK (VALUE IS NOT NULL)",
        "CREATE DOMAIN pos AS int CHECK (VALUE > 0)",
        "CREATE TABLE t (v d)",
    ] {
        execute(&mut s, sql);
    }
    for (sql, value, state) in [
        ("INSERT INTO t VALUES ($1)", None, "23502"),
        ("SELECT $1::d", None, "23502"),
        ("SELECT $1::e", None, "23502"),
        ("SELECT $1::d IS NULL", None, "23502"),
        ("SELECT $1::c", None, "23514"),
        ("SELECT $1::pos", Some("-5"), "23514"),
        ("INSERT INTO t VALUES ($1)", Some("1"), ""),
        ("SELECT $1::pos", None, ""),
        ("SELECT $1::d[]", None, ""),
    ] {
        let got = run(&mut s, sql, value).err().unwrap_or_default();
        assert_eq!(got, state, "{sql} {value:?}");
    }
    assert_eq!(seen(&mut s, "SELECT count(*) FROM t WHERE v IS NOT NULL"), "1");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM t"), "1");
}

#[test]
fn a_prepared_statement_run_with_typed_values_obeys_domains() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE DOMAIN d AS int NOT NULL", "CREATE TABLE t (v d)"] {
        execute(&mut s, sql);
    }
    s.parse("put", "INSERT INTO t VALUES ($1)", &[]).expect("parse");
    s.sync().expect("sync");
    let error = s.execute_prepared("put", &[Datum::Null]).map(drop).map_err(|e| e.sqlstate.code().to_string());
    assert_eq!(error, Err("23502".to_string()));
    assert_eq!(seen(&mut s, "SELECT count(*) FROM t"), "0");
}

/// The elements of an array and the fields of a row value are checked like the value itself.
#[test]
fn a_bound_parameter_that_holds_a_domain_obeys_it() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE DOMAIN pos AS int CHECK (VALUE > 0)", "CREATE TYPE pair AS (a pos, b int)"] {
        execute(&mut s, sql);
    }
    assert_eq!(run(&mut s, "SELECT $1::pos[]", Some("{1,-5}")), Err("23514".to_string()));
    assert_eq!(run(&mut s, "SELECT $1::pair", Some("(-5,1)")), Err("23514".to_string()));
    assert_eq!(run(&mut s, "SELECT $1::pair", None), Ok(()));
}
