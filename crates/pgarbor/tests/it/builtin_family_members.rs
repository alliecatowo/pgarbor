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
            "SELECT count(*) = 1 FROM pg_amop WHERE amopfamily = 1976 AND amoplefttype = 'int4'::regtype \
             AND amoprighttype = 'int4'::regtype AND amopstrategy = 3"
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

/// A second name for `int8` whose equality with `int8` a user added to `integer_ops`, with `int8`'s own comparison.
const ALIAS: &str = "
    CREATE TYPE int8alias1;
    CREATE FUNCTION int8alias1in(cstring) RETURNS int8alias1 STRICT IMMUTABLE LANGUAGE internal AS 'int8in';
    CREATE FUNCTION int8alias1out(int8alias1) RETURNS cstring STRICT IMMUTABLE LANGUAGE internal AS 'int8out';
    CREATE TYPE int8alias1 (input = int8alias1in, output = int8alias1out, like = int8);
    CREATE CAST (int8 AS int8alias1) WITHOUT FUNCTION;
    CREATE CAST (int8alias1 AS int8) WITHOUT FUNCTION;
    CREATE FUNCTION int8alias1eq(int8, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8eq';
    CREATE OPERATOR = (procedure = int8alias1eq, leftarg = int8, rightarg = int8alias1, restrict = eqsel, join = eqjoinsel, merges);
    ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int8, int8alias1);
    CREATE FUNCTION int8alias1cmp(int8, int8alias1) RETURNS int STRICT IMMUTABLE LANGUAGE internal AS 'btint8cmp';
    ALTER OPERATOR FAMILY integer_ops USING btree ADD FUNCTION 1 int8alias1cmp(int8, int8alias1);
    CREATE TABLE ec0 (ff int8 PRIMARY KEY, f1 int8);
    INSERT INTO ec0 VALUES (42, 42), (43, 42), (7, 7);
    SET enable_seqscan = off";

#[test]
fn added_equality_derives_and_searches_the_index() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, ALIAS);
    let lines = |s: &mut pgarbor::Session, sql: &str| -> Vec<String> {
        rows(s, sql).into_iter().map(|r| format!("{:?}", r[0])).collect()
    };
    let text = |line: &str| format!("{:?}", pgarbor_types::Datum::Text(line.into()));
    let plan = lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM ec0 WHERE ff = f1 AND f1 = '42'::int8alias1");
    assert_eq!(
        plan,
        [
            text("Index Scan using ec0_pkey on ec0"),
            text("  Index Cond: (ff = '42'::int8alias1)"),
            text("  Filter: (f1 = '42'::int8alias1)"),
        ]
    );
    assert_eq!(rows(&mut s, "SELECT * FROM ec0 WHERE ff = f1 AND f1 = '42'::int8alias1").len(), 1);
    assert_eq!(rows(&mut s, "SELECT * FROM ec0 WHERE ff = '43'::int8alias1").len(), 1);
}

#[test]
fn an_added_operator_that_differs_from_the_comparison_decides() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION c(int4, oid) RETURNS int4 LANGUAGE internal IMMUTABLE STRICT AS 'btint4cmp';
         CREATE FUNCTION never(int4, oid) RETURNS bool LANGUAGE sql IMMUTABLE STRICT AS 'select false';
         CREATE OPERATOR =!= (leftarg = int4, rightarg = oid, function = never);
         ALTER OPERATOR FAMILY integer_ops USING btree
             ADD OPERATOR 3 =!= (int4, oid), FUNCTION 1 (int4, oid) c(int4, oid);
         CREATE TABLE a (x int PRIMARY KEY);
         INSERT INTO a SELECT generate_series(1, 2000);
         ANALYZE a;
         SET enable_seqscan = off",
    );
    assert_eq!(rows(&mut s, "SELECT x FROM a WHERE x =!= 5::oid"), Vec::<Vec<Datum>>::new());
}

#[test]
fn a_file_with_a_changed_builtin_family_is_refused_by_builds_that_do_not_know_the_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("families.pga");
    // The feature flags of the newest superblock slot (offsets as in `long_value_file_format`).
    let flags = || {
        let bytes = std::fs::read(&path).expect("read");
        let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("word"));
        let newest = if word(4096 + 48) > word(48) { 4096 } else { 0 };
        word(newest + 16)
    };
    let run = |sql: &str| {
        let db = Database::open(&path, Default::default()).expect("open");
        execute(&mut crate::support::session(&db, "main"), sql);
    };
    Database::create(&path, Default::default()).expect("create");
    run("CREATE TABLE t (a int)");
    assert_eq!(flags() & pgarbor_storage::FEATURE_BUILTIN_FAMILY_MEMBERS, 0);
    run("CREATE FUNCTION c(int4, oid) RETURNS int4 LANGUAGE internal IMMUTABLE STRICT AS 'btint4cmp';
         ALTER OPERATOR FAMILY integer_ops USING btree ADD FUNCTION 1 (int4, oid) c(int4, oid)");
    assert_ne!(flags() & pgarbor_storage::FEATURE_BUILTIN_FAMILY_MEMBERS, 0);
}
