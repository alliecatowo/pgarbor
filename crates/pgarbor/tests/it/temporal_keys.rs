//! Keys `WITHOUT OVERLAPS` and `PERIOD` foreign keys. Expectations from PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session() -> (Database, Session) {
    let db = Database::in_memory().expect("database");
    let s = db.session("main", SessionOptions::default()).expect("session");
    (db, s)
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// SQLSTATE and message of a statement that fails.
fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let error = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql} succeeded"));
    assert_eq!((error.sqlstate.code(), error.message.as_str()), (code, message), "{sql}");
}

fn rows(s: &mut Session, sql: &str) -> usize {
    match &s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).last().expect("result").result {
        StatementResult::Rows { rows, .. } => rows.len(),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_key_without_overlaps_keeps_periods_apart() {
    let (_db, mut s) = session();
    run(&mut s, "CREATE TABLE te(i int4range, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS))");
    run(&mut s, "INSERT INTO te VALUES ('[1,2)', '[2020-01-01,2020-02-01)'), ('[1,2)', '[2020-02-01,2020-03-01)'), ('[2,3)', '[2020-01-01,2020-02-01)')");
    let conflict = "conflicting key value violates exclusion constraint \"te_pkey\"";
    fails(&mut s, "INSERT INTO te VALUES ('[1,2)', '[2020-01-15,2020-01-16)')", "23P01", conflict);
    fails(&mut s, "UPDATE te SET i = '[1,2)' WHERE i = '[2,3)'", "23P01", conflict);
    let empty = "empty WITHOUT OVERLAPS value found in column \"v\" in relation \"te\"";
    fails(&mut s, "INSERT INTO te VALUES ('[5,6)', 'empty')", "23514", empty);
    fails(&mut s, "INSERT INTO te VALUES ('[1,2)', NULL)", "23502", "null value in column \"v\" of relation \"te\" violates not-null constraint");
    run(&mut s, "INSERT INTO te VALUES ('[1,2)', '[2020-01-15,2020-01-16)') ON CONFLICT DO NOTHING");
    assert_eq!(rows(&mut s, "SELECT * FROM te"), 3);
    fails(
        &mut s,
        "INSERT INTO te VALUES ('[1,2)', '[2020-01-15,2020-01-16)') ON CONFLICT ON CONSTRAINT te_pkey DO UPDATE SET v = NULL",
        "42809",
        "ON CONFLICT DO UPDATE not supported with exclusion constraints",
    );
    assert_eq!(
        rows(&mut s, "SELECT 1 FROM pg_constraint JOIN pg_index ON indexrelid = conindid WHERE conname = 'te_pkey' AND conperiod AND indisunique AND indisexclusion AND conexclop = '{3882,3888}' AND pg_get_constraintdef(pg_constraint.oid) = 'PRIMARY KEY (i, v WITHOUT OVERLAPS)'"),
        1
    );
}

#[test]
fn keys_without_overlaps_are_deferred_copied_and_retyped() {
    let (_db, mut s) = session();
    run(&mut s, "CREATE TABLE t(i int4range, v daterange, UNIQUE (i, v WITHOUT OVERLAPS) DEFERRABLE INITIALLY DEFERRED)");
    run(&mut s, "INSERT INTO t VALUES (NULL, '[2020-01-01,2020-02-01)'), (NULL, '[2020-01-01,2020-02-01)')");
    fails(&mut s, "INSERT INTO t VALUES (NULL, 'empty')", "23514", "empty WITHOUT OVERLAPS value found in column \"v\" in relation \"t\"");
    run(&mut s, "BEGIN; INSERT INTO t VALUES ('[1,2)', '[2020-01-01,2020-02-01)'), ('[1,2)', '[2020-01-01,2020-02-01)')");
    fails(&mut s, "COMMIT", "23P01", "conflicting key value violates exclusion constraint \"t_i_v_key\"");
    run(&mut s, "CREATE TABLE u(LIKE t INCLUDING ALL); ALTER TABLE u ALTER v TYPE datemultirange USING datemultirange(v)");
    run(&mut s, "INSERT INTO u VALUES ('[1,2)', '{[2020-01-01,2020-02-01),[2021-01-01,2021-02-01)}')");
    fails(&mut s, "INSERT INTO u VALUES ('[1,2)', '{[2021-01-15,2021-03-01)}')", "23P01", "conflicting key value violates exclusion constraint \"u_i_v_key\"");
    fails(&mut s, "ALTER TABLE u ALTER v TYPE text", "42804", "column \"v\" in WITHOUT OVERLAPS is not a range or multirange type");
    run(&mut s, "CREATE TABLE n(i int4range, v daterange, UNIQUE NULLS NOT DISTINCT (i, v WITHOUT OVERLAPS)); INSERT INTO n VALUES (NULL, '[2020-01-01,2020-02-01)')");
    fails(&mut s, "INSERT INTO n VALUES (NULL, '[2020-01-31,2020-03-01)')", "23P01", "conflicting key value violates exclusion constraint \"n_i_v_key\"");
}

#[test]
fn a_key_without_overlaps_needs_a_range_and_equality() {
    let (_db, mut s) = session();
    let cases = [
        ("(i int, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS))", "42704", "data type integer has no default operator class for access method \"gist\""),
        ("(i int4range, v int, PRIMARY KEY (i, v WITHOUT OVERLAPS))", "42804", "column \"v\" in WITHOUT OVERLAPS is not a range or multirange type"),
        ("(v daterange, PRIMARY KEY (v WITHOUT OVERLAPS))", "42601", "constraint using WITHOUT OVERLAPS needs at least two columns"),
        ("(i point, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS))", "42704", "could not identify an equality operator for type point"),
        ("(i int4range, v daterange, PRIMARY KEY (i WITHOUT OVERLAPS, v))", "42601", "syntax error at or near \",\""),
        ("(i int4range, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS)) PARTITION BY RANGE (v)", "0A000", "cannot match partition key to index on column \"v\" using non-equal operator \"&&\""),
    ];
    for (definition, code, message) in cases {
        fails(&mut s, &format!("CREATE TABLE bad {definition}"), code, message);
    }
    run(&mut s, "CREATE TABLE p(i int4range, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS)) PARTITION BY LIST (i); CREATE TABLE p1 PARTITION OF p FOR VALUES IN ('[1,2)')");
    run(&mut s, "INSERT INTO p VALUES ('[1,2)', '[2020-01-01,2020-02-01)')");
    fails(&mut s, "INSERT INTO p VALUES ('[1,2)', '[2020-01-01,2020-02-01)')", "23P01", "conflicting key value violates exclusion constraint \"p1_pkey\"");
}
