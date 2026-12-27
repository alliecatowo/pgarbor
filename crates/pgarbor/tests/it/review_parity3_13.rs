//! Review findings of the parity3/13 layer: catalog and privilege checks, publication filters, upserts, PL/pgSQL
//! INTO, name resolution, FROM-clause syntax checks and partitionwise plans. The values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn create_table_as_refuses_the_schema_before_the_query_draws_from_a_sequence() {
    // PG creates the table, which checks CREATE on its schema, before the query runs: the sequence is not advanced.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE writer; CREATE SEQUENCE s; GRANT USAGE ON SEQUENCE s TO writer");
    assert_eq!(seen(&mut s, "SET ROLE writer; CREATE TABLE t AS SELECT nextval('s') AS n"), "42501 permission denied for schema public");
    execute(&mut s, "RESET ROLE");
    assert_eq!(seen(&mut s, "SELECT last_value, is_called FROM s"), "1|f");
}

#[test]
fn partitionwise_join_pairs_only_partitions_whose_keys_share_the_clause_collation() {
    // The clause is a nondeterministic collation, which calls 'a' and 'A' equal, but the keys are partitioned under
    // "C": PG does not join the partitions pairwise, so the rows that match across partitions are all found.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
        CREATE TABLE l (k text, v int) PARTITION BY LIST (k COLLATE \"C\");
        CREATE TABLE l_a PARTITION OF l FOR VALUES IN ('a');
        CREATE TABLE l_b PARTITION OF l FOR VALUES IN ('A');
        CREATE TABLE r (k text, v int) PARTITION BY LIST (k COLLATE \"C\");
        CREATE TABLE r_a PARTITION OF r FOR VALUES IN ('a');
        CREATE TABLE r_b PARTITION OF r FOR VALUES IN ('A');
        INSERT INTO l VALUES ('a', 1), ('A', 2);
        INSERT INTO r VALUES ('a', 10), ('A', 20);
        SET enable_partitionwise_join = on",
    );
    assert_eq!(
        seen(&mut s, "SELECT l.v, r.v FROM l JOIN r ON l.k = r.k COLLATE ci ORDER BY 1, 2"),
        "1|10; 1|20; 2|10; 2|20"
    );
}

#[test]
fn partitionwise_aggregate_over_a_nested_join_counts_each_group_once() {
    // Both tables are partitioned by k and then by s; the join on both keys is split again, and a grouping by k
    // must not be done per flattened child.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE p (k int, s int, v int) PARTITION BY RANGE (k);
        CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10) PARTITION BY LIST (s);
        CREATE TABLE p1a PARTITION OF p1 FOR VALUES IN (1);
        CREATE TABLE p1b PARTITION OF p1 FOR VALUES IN (2);
        CREATE TABLE q (k int, s int, w int) PARTITION BY RANGE (k);
        CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10) PARTITION BY LIST (s);
        CREATE TABLE q1a PARTITION OF q1 FOR VALUES IN (1);
        CREATE TABLE q1b PARTITION OF q1 FOR VALUES IN (2);
        INSERT INTO p SELECT 5, 1 + g % 2, g FROM generate_series(1, 6) g;
        INSERT INTO q SELECT 5, 1 + g % 2, g FROM generate_series(1, 6) g;
        ANALYZE;
        SET enable_partitionwise_join = on;
        SET enable_partitionwise_aggregate = on",
    );
    assert_eq!(
        seen(&mut s, "SELECT p.k, count(*) FROM p JOIN q ON p.k = q.k AND p.s = q.s GROUP BY p.k ORDER BY 1"),
        "5|18"
    );
}

#[test]
fn upsert_into_a_parent_does_not_check_a_published_inheritance_child() {
    // PG: the upsert changes rows of par only; kid, which publishes updates without a replica identity, is not a
    // result relation of INSERT.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE par (id int PRIMARY KEY, v int);
        CREATE TABLE kid () INHERITS (par);
        CREATE PUBLICATION pk FOR TABLE kid;
        INSERT INTO par VALUES (1, 1)",
    );
    assert_eq!(seen(&mut s, "INSERT INTO par VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET v = excluded.v"), "");
    assert_eq!(seen(&mut s, "SELECT v FROM par"), "5");
}

#[test]
fn dynamic_into_takes_the_first_row_under_too_many_rows_extra_check() {
    // PG `exec_stmt_dynexecute` only checks STRICT; the extra check applies to static statements.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION fd() RETURNS int LANGUAGE plpgsql AS $$ DECLARE r int; BEGIN EXECUTE 'SELECT 1 UNION ALL SELECT 2' INTO r; RETURN r; END $$;
        CREATE FUNCTION fs() RETURNS int LANGUAGE plpgsql AS $$ DECLARE r int; BEGIN SELECT x INTO r FROM (VALUES (1), (2)) v(x); RETURN r; END $$;
        SET plpgsql.extra_errors = 'too_many_rows'",
    );
    assert_eq!(seen(&mut s, "SELECT fd()"), "1");
    assert_eq!(seen(&mut s, "SELECT fs()"), "P0003 query returned more than one row");
}

#[test]
fn whole_row_argument_reports_a_variable_and_a_from_alias_of_the_same_name() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE tt (a int);
        INSERT INTO tt VALUES (7);
        CREATE FUNCTION fx(x tt) RETURNS int LANGUAGE sql AS 'SELECT (x).a';
        CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS $$ DECLARE rec tt; r int; BEGIN SELECT fx(rec.*) INTO r FROM tt rec; RETURN r; END $$",
    );
    assert_eq!(seen(&mut s, "SELECT f()"), "42702 column reference \"rec.*\" is ambiguous");
}

#[test]
fn window_function_inside_extract_is_not_a_from_item() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    assert_eq!(
        seen(
            &mut s,
            "SELECT (extract(epoch FROM max(ts) OVER (ORDER BY ts)))::text FROM (VALUES (timestamp '2000-01-01')) AS v(ts)"
        ),
        "946684800.000000"
    );
}

#[test]
fn subscription_failover_is_refused_before_the_publishers_slot_would_need_changing() {
    // PG `AlterSubscription` alters the slot on the publisher for a disabled subscription with a slot: no publisher
    // here, so the change is refused and the catalog keeps its value.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SUBSCRIPTION s1 CONNECTION 'dbname=x' PUBLICATION p WITH (connect = false)");
    let e = s.simple_query("ALTER SUBSCRIPTION s1 SET (failover = true)").expect_err("ALTER SUBSCRIPTION s1 SET (failover = true)");
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(seen(&mut s, "SELECT subfailover FROM pg_subscription WHERE subname = 's1'"), "f");
}
