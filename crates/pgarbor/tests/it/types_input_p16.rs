//! Type input and output behavior; expectations are PostgreSQL 18.6's.

use pgarbor::{Database, SessionOptions};

fn run(sql: &str) {
    let db = Database::in_memory().unwrap();
    let mut session = db.session("main", SessionOptions::default()).unwrap();
    session.simple_query(sql).unwrap();
}

#[test]
fn regproc_qualifies_an_overloaded_name() {
    run("DO $$ BEGIN
           ASSERT 'abs(integer)'::regprocedure::regproc::text = 'pg_catalog.abs';
           ASSERT 'int4in'::regproc::text = 'int4in';
         END $$");
}

#[test]
fn the_statement_clock_has_microsecond_resolution() {
    // Twenty transactions that all start on a whole millisecond would mean a truncated clock.
    let db = Database::in_memory().unwrap();
    let mut session = db.session("main", SessionOptions::default()).unwrap();
    let whole = "DO $$ BEGIN ASSERT extract(microseconds from now())::bigint % 1000 <> 0; END $$";
    assert!((0..20).any(|_| session.simple_query(whole).is_ok()));
}

#[test]
fn interval_week_fields_come_from_the_broken_down_fields() {
    run("DO $$ BEGIN
           ASSERT to_char(interval '0', 'IW IYYY IDDD') = '48 -001 331';
           ASSERT to_char(interval '14 mons -500 days', 'IW IYYY IDDD WW') = '-14 0000 -105 -10';
         END $$");
}

#[test]
fn update_assigns_through_fields_and_subscripts() {
    run("CREATE TYPE ct1 AS (tags text[], z int);
         CREATE TABLE u1(c ct1, l ct1[]);
         INSERT INTO u1 VALUES (NULL, NULL);
         UPDATE u1 SET c.tags[2] = 'z';
         UPDATE u1 SET l[1].z = 3;
         DO $$ BEGIN
           ASSERT (SELECT c::text FROM u1) = '([2:2]={z},)';
           ASSERT (SELECT l::text FROM u1) = '{\"(,3)\"}';
         END $$");
}

#[test]
fn posix_and_linked_time_zone_names() {
    run("SET timezone = 'UTC';
         DO $$ BEGIN
           ASSERT '2024-01-01 12:00 EST5EDT'::timestamptz = '2024-01-01 17:00+00'::timestamptz;
           ASSERT '2024-01-02 03:04 UTC+4'::timestamptz = '2024-01-02 07:04+00'::timestamptz;
         END $$;
         SET timezone = 'localtime';
         DO $$ BEGIN
           ASSERT current_setting('timezone') = 'localtime';
           BEGIN
             PERFORM set_config('timezone', 'default', false);
             ASSERT false;
           EXCEPTION WHEN invalid_parameter_value THEN NULL;
           END;
         END $$");
}
