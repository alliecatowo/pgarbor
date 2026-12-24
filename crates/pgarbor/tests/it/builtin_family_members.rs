//! ALTER OPERATOR FAMILY ... ADD / DROP on a built-in family (PostgreSQL 18.7 messages).
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The `int8alias1` type of PostgreSQL's equivclass test, with its equality operator.
fn make_int8alias1(s: &mut pgarbor::Session) {
    execute(s, "CREATE TYPE int8alias1");
    execute(s, "CREATE FUNCTION int8alias1in(cstring) RETURNS int8alias1 STRICT IMMUTABLE LANGUAGE internal AS 'int8in'");
    execute(s, "CREATE FUNCTION int8alias1out(int8alias1) RETURNS cstring STRICT IMMUTABLE LANGUAGE internal AS 'int8out'");
    execute(
        s,
        "CREATE TYPE int8alias1 (input = int8alias1in, output = int8alias1out, like = int8)",
    );
    execute(s, "CREATE FUNCTION int8alias1eq(int8alias1, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8eq'");
    execute(
        s,
        "CREATE OPERATOR = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias1, \
         commutator = =, restrict = eqsel, join = eqjoinsel, merges)",
    );
}

#[test]
fn added_member_of_builtin_family_is_listed_and_others_stay() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    make_int8alias1(&mut s);
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int8alias1, int8alias1)");
    assert_eq!(
        rows(
            &mut s,
            "SELECT EXISTS (SELECT 1 FROM pg_amop a JOIN pg_opfamily f ON f.oid = a.amopfamily \
             WHERE f.opfname = 'integer_ops' AND a.amoplefttype = 'int8alias1'::regtype AND a.amopstrategy = 3)"
        ),
        [[Datum::Bool(true)]]
    );
    // The built-in members are still there, and the family still has one row per access method.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) = 2 FROM pg_opfamily WHERE opfname = 'integer_ops'"
        ),
        [[Datum::Bool(true)]]
    );
    assert_eq!(
        rows(
            &mut s,
            "SELECT EXISTS (SELECT 1 FROM pg_amop WHERE amopfamily = 1976 AND amoplefttype = 'int4'::regtype \
             AND amoprighttype = 'int4'::regtype AND amopstrategy = 3)"
        ),
        [[Datum::Bool(true)]]
    );
}

#[test]
fn duplicate_member_of_builtin_family_is_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let error = s
        .simple_query("ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int4, int4)")
        .unwrap_err();
    assert_eq!(
        (error.sqlstate.code(), error.message.as_str()),
        ("42710", "operator 3(integer,integer) already exists in operator family \"integer_ops\"")
    );
}

#[test]
fn built_in_members_cannot_be_dropped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let error = s
        .simple_query("ALTER OPERATOR FAMILY integer_ops USING btree DROP OPERATOR 3 (int4, int2)")
        .unwrap_err();
    assert_eq!(
        (error.sqlstate.code(), error.message.as_str()),
        (
            "2BP01",
            "cannot drop operator 3 (integer, smallint) of operator family integer_ops for access method btree: \
             =(integer,smallint) because it is required by the database system"
        )
    );
}
