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

#[test]
fn a_period_must_be_covered_by_the_referenced_rows() {
    let (_db, mut s) = session();
    run(&mut s, "CREATE TABLE p(i int4range, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS))");
    run(&mut s, "CREATE TABLE q(i int4range, v daterange, FOREIGN KEY (i, PERIOD v) REFERENCES p)");
    assert_eq!(
        rows(&mut s, "SELECT 1 FROM pg_constraint WHERE conname = 'q_i_v_fkey' AND conperiod AND conpfeqop = '{3882,3888}' AND pg_get_constraintdef(oid) = 'FOREIGN KEY (i, PERIOD v) REFERENCES p(i, PERIOD v)'"),
        1
    );
    run(&mut s, "INSERT INTO p VALUES ('[1,2)', '[2020-01-01,2020-02-01)'), ('[1,2)', '[2020-02-01,2020-03-01)'), ('[1,2)', '[2020-04-01,2020-05-01)')");
    run(&mut s, "INSERT INTO q VALUES ('[1,2)', '[2020-01-10,2020-02-10)'), ('[2,3)', NULL)");
    let missing = "insert or update on table \"q\" violates foreign key constraint \"q_i_v_fkey\"";
    for period in ["[2020-01-10,2020-04-10)", "empty"] {
        fails(&mut s, &format!("INSERT INTO q VALUES ('[1,2)', '{period}')"), "23503", missing);
    }
    let referenced = "update or delete on table \"p\" violates foreign key constraint \"q_i_v_fkey\" on table \"q\"";
    fails(&mut s, "DELETE FROM p WHERE v @> date '2020-01-05'", "23503", referenced);
    fails(&mut s, "UPDATE p SET v = '[2020-01-15,2020-02-01)' WHERE v @> date '2020-01-05'", "23503", referenced);
    // Nothing needs the rows and days that go here.
    run(&mut s, "DELETE FROM p WHERE v @> date '2020-04-05'; UPDATE p SET v = '[2020-01-05,2020-02-01)' WHERE v @> date '2020-01-05'");
    run(&mut s, "UPDATE q SET v = '[2020-01-10,2020-01-11)' WHERE i = '[1,2)'; DELETE FROM p WHERE v @> date '2020-02-05'");
}

#[test]
fn both_sides_of_a_temporal_reference_use_period() {
    let (_db, mut s) = session();
    run(&mut s, "CREATE TABLE p(i int4range, v daterange, PRIMARY KEY (i, v WITHOUT OVERLAPS)); CREATE TABLE plain(i int4range, v daterange, PRIMARY KEY (i, v))");
    let cases = [
        ("(i, v) REFERENCES p", "42830", "foreign key uses PERIOD on the referenced table but not the referencing table"),
        ("(i, v) REFERENCES p (i, v)", "42830", "foreign key must use PERIOD when referencing a primary key using WITHOUT OVERLAPS"),
        ("(i, PERIOD v) REFERENCES p (i, v)", "42830", "foreign key uses PERIOD on the referencing table but not the referenced table"),
        ("(i, v) REFERENCES p (i, PERIOD v)", "42830", "foreign key uses PERIOD on the referenced table but not the referencing table"),
        ("(i, PERIOD v) REFERENCES p ON DELETE CASCADE", "0A000", "unsupported ON DELETE action for foreign key constraint using PERIOD"),
        ("(i, PERIOD v) REFERENCES p ON UPDATE RESTRICT", "0A000", "unsupported ON UPDATE action for foreign key constraint using PERIOD"),
        ("(i, PERIOD v) REFERENCES plain", "42704", "could not identify an overlaps operator for foreign key"),
        ("(i, PERIOD v) REFERENCES plain (i, PERIOD v)", "42830", "there is no unique constraint matching given keys for referenced table \"plain\""),
        ("(i, PERIOD t) REFERENCES p", "42804", "foreign key constraint \"bad_i_t_fkey\" cannot be implemented"),
        ("(PERIOD v) REFERENCES p", "42601", "syntax error at or near \"v\""),
    ];
    for (key, code, message) in cases {
        fails(&mut s, &format!("CREATE TABLE bad(i int4range, v daterange, t tsrange, FOREIGN KEY {key})"), code, message);
    }
}

#[test]
fn no_index_reads_a_virtual_generated_column() {
    let (_db, mut s) = session();
    let refused = |what: &str| format!("{what} on virtual generated columns are not supported");
    let column = "i int4range, a int, r int4range GENERATED ALWAYS AS (int4range(a, a + 1)) VIRTUAL, n int GENERATED ALWAYS AS (a + 1) VIRTUAL";
    fails(&mut s, &format!("CREATE TABLE v({column}, PRIMARY KEY (i, r WITHOUT OVERLAPS))"), "0A000", &refused("primary keys"));
    fails(&mut s, &format!("CREATE TABLE v({column}, UNIQUE (n))"), "0A000", &refused("unique constraints"));
    run(&mut s, &format!("CREATE TABLE v({column})"));
    fails(&mut s, "ALTER TABLE v ADD PRIMARY KEY (n)", "0A000", &refused("primary keys"));
    for index in ["v(n)", "v((n + 1))", "v(a) WHERE n > 1", "v(a) INCLUDE (n)"] {
        fails(&mut s, &format!("CREATE INDEX ON {index}"), "0A000", &refused("indexes"));
    }
}
