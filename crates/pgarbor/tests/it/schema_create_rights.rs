//! What gives a schema a new object or name needs CREATE on it, from the owner of the table or routine too.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

const DENIED: &str = "42501 permission denied for schema c";

#[test]
fn owners_need_create_on_the_schema() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r", "CREATE ROLE d", "GRANT d TO r",
        "CREATE SCHEMA c", "GRANT USAGE ON SCHEMA c TO r, d",
        "CREATE TABLE c.t(a int, b int)", "CREATE INDEX i ON c.t(b)", "ALTER TABLE c.t OWNER TO r",
        "CREATE FUNCTION c.f() RETURNS int LANGUAGE sql AS 'SELECT 1'", "ALTER FUNCTION c.f() OWNER TO r",
        "CREATE AGGREGATE c.g(int) (SFUNC = int4pl, STYPE = int)", "ALTER AGGREGATE c.g(int) OWNER TO r",
        // A partitioned table in a schema of r, with a partition in c.
        "CREATE SCHEMA own AUTHORIZATION r", "CREATE TABLE own.p(a int, b int) PARTITION BY RANGE (a)",
        "CREATE TABLE c.p1 PARTITION OF own.p FOR VALUES FROM (0) TO (10)", "ALTER TABLE own.p OWNER TO r", "ALTER TABLE c.p1 OWNER TO r",
        "SET ROLE r",
    ] {
        execute(&mut s, sql);
    }
    for sql in [
        "CREATE INDEX ON c.t(a)",
        "CREATE INDEX CONCURRENTLY ON c.t(a)",
        "CREATE INDEX IF NOT EXISTS i ON c.t(a)",
        "ALTER INDEX c.i RENAME TO j",
        "ALTER TABLE c.t ADD PRIMARY KEY (a)",
        "ALTER TABLE c.t ADD UNIQUE (a)",
        "ALTER TABLE c.t ADD EXCLUDE USING btree (a WITH =)",
        "ALTER TABLE c.t ADD COLUMN q serial",
        "ALTER TABLE c.t ADD COLUMN q int GENERATED ALWAYS AS IDENTITY",
        "ALTER FUNCTION c.f() RENAME TO ff",
        "ALTER FUNCTION c.f() OWNER TO d",
        "ALTER ROUTINE c.f() OWNER TO d",
        "ALTER AGGREGATE c.g(int) OWNER TO d",
        "CREATE INDEX ON own.p(a)",
        "ALTER TABLE own.p ADD PRIMARY KEY (a)",
    ] {
        assert_eq!(seen(&mut s, sql), DENIED, "{sql}");
    }
    for sql in [
        "CREATE INDEX ON ONLY own.p(a)",
        "ALTER TABLE c.t ADD CHECK (a > 0)",
        "ALTER TABLE c.t ADD COLUMN q int",
        "ALTER FUNCTION c.f() OWNER TO r",
        "RESET ROLE", "GRANT CREATE ON SCHEMA c TO r, d", "SET ROLE r",
        "CREATE INDEX ON own.p(a)",
        "ALTER INDEX c.i RENAME TO j",
        "ALTER TABLE c.t ADD PRIMARY KEY (a)",
        "ALTER FUNCTION c.f() OWNER TO d",
    ] {
        execute(&mut s, sql);
    }
}

#[test]
fn a_routine_that_keeps_its_owner_is_not_checked() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE r", "CREATE ROLE other",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'", "ALTER FUNCTION f() OWNER TO r",
        "SET ROLE other", "ALTER FUNCTION f() OWNER TO r",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "ALTER FUNCTION f() OWNER TO other"), "42501 must be owner of function f");
}
