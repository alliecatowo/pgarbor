//! Wave 8 Lane 8e integration tests: pushdown RLS/cross-type EC, correlated SubPlan parallel safety,
//! and partitionwise non-splittable aggregate correctness.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, seen, session};

fn plan_text(s: &mut Session, sql: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {sql}"))
        .into_iter()
        .map(|r| match r.as_slice() {
            [Datum::Text(line)] => line.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn enable_parallel(s: &mut Session) {
    for setting in [
        "parallel_setup_cost = 0",
        "parallel_tuple_cost = 0",
        "min_parallel_table_scan_size = 0",
        "max_parallel_workers_per_gather = 4",
    ] {
        execute(s, &format!("SET {setting}"));
    }
}

fn setup_equivclass(s: &mut Session) {
    for stmt in [
        "create type int8alias1",
        "create function int8alias1in(cstring) returns int8alias1 strict immutable language internal as 'int8in'",
        "create function int8alias1out(int8alias1) returns cstring strict immutable language internal as 'int8out'",
        "create type int8alias1 (input = int8alias1in, output = int8alias1out, like = int8)",
        "create type int8alias2",
        "create function int8alias2in(cstring) returns int8alias2 strict immutable language internal as 'int8in'",
        "create function int8alias2out(int8alias2) returns cstring strict immutable language internal as 'int8out'",
        "create type int8alias2 (input = int8alias2in, output = int8alias2out, like = int8)",
        "create cast (int8 as int8alias1) without function",
        "create cast (int8 as int8alias2) without function",
        "create cast (int8alias1 as int8) without function",
        "create cast (int8alias2 as int8) without function",
        "create function int8alias1eq(int8alias1, int8alias1) returns bool strict immutable language internal as 'int8eq'",
        "create operator = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias1, commutator = =, restrict = eqsel, join = eqjoinsel, merges)",
        "alter operator family integer_ops using btree add operator 3 = (int8alias1, int8alias1)",
        "create function int8alias2eq(int8alias2, int8alias2) returns bool strict immutable language internal as 'int8eq'",
        "create operator = (procedure = int8alias2eq, leftarg = int8alias2, rightarg = int8alias2, commutator = =, restrict = eqsel, join = eqjoinsel, merges)",
        "alter operator family integer_ops using btree add operator 3 = (int8alias2, int8alias2)",
        "create function int8alias1eq(int8, int8alias1) returns bool strict immutable language internal as 'int8eq'",
        "create operator = (procedure = int8alias1eq, leftarg = int8, rightarg = int8alias1, restrict = eqsel, join = eqjoinsel, merges)",
        "alter operator family integer_ops using btree add operator 3 = (int8, int8alias1)",
        "create function int8alias1eq(int8alias1, int8alias2) returns bool strict immutable language internal as 'int8eq'",
        "create operator = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias2, restrict = eqsel, join = eqjoinsel, merges)",
        "alter operator family integer_ops using btree add operator 3 = (int8alias1, int8alias2)",
        "create function int8alias1lt(int8alias1, int8alias1) returns bool strict immutable language internal as 'int8lt'",
        "create operator < (procedure = int8alias1lt, leftarg = int8alias1, rightarg = int8alias1)",
        "alter operator family integer_ops using btree add operator 1 < (int8alias1, int8alias1)",
        "create function int8alias1cmp(int8, int8alias1) returns int strict immutable language internal as 'btint8cmp'",
        "alter operator family integer_ops using btree add function 1 int8alias1cmp (int8, int8alias1)",
        "create table ec0 (ff int8 primary key, f1 int8, f2 int8)",
        "create table ec1 (ff int8 primary key, f1 int8alias1, f2 int8alias2)",
        "create table ec2 (xf int8 primary key, x1 int8alias1, x2 int8alias2)",
        "set enable_hashjoin = off",
        "set enable_mergejoin = off",
    ] {
        execute(s, stmt);
    }
}

#[test]
fn equivclass_cross_type_no_premature_dup_and_rls_blocks_non_leakproof() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main");
    let s = &mut s;
    setup_equivclass(s);

    // equivclass:165 — exact PG 18.7 plan without duplicate Index Cond.
    let p165 = plan_text(s, "select * from ec1, ec2 where ff = x1 and '42'::int8 = x1");
    assert!(!p165.contains("(ff = '42'::bigint) AND (ff = '42'::bigint)"), "duplicate Index Cond:\n{p165}");
    assert_eq!(
        p165.lines().map(str::trim).collect::<Vec<_>>(),
        [
            "Nested Loop",
            "Join Filter: (ec1.ff = ec2.x1)",
            "->  Index Scan using ec1_pkey on ec1",
            "Index Cond: (ff = '42'::bigint)",
            "->  Seq Scan on ec2",
            "Filter: ('42'::bigint = x1)",
        ],
        "equivclass:165 plan mismatch:\n{p165}"
    );

    // equivclass:403 (without RLS) vs equivclass:411 (with RLS active).
    execute(s, "alter table ec1 enable row level security");
    execute(s, "create policy p1 on ec1 using (f1 < '5'::int8alias1)");
    execute(s, "create user regress_user_ectest");
    execute(s, "grant select on ec0 to regress_user_ectest");
    execute(s, "grant select on ec1 to regress_user_ectest");

    let p403 = plan_text(s, "select * from ec0 a, ec1 b where a.ff = b.ff and a.ff = 43::bigint::int8alias1");
    assert_eq!(
        p403.lines().map(str::trim).collect::<Vec<_>>(),
        [
            "Nested Loop",
            "->  Index Scan using ec0_pkey on ec0 a",
            "Index Cond: (ff = '43'::int8alias1)",
            "->  Index Scan using ec1_pkey on ec1 b",
            "Index Cond: (ff = '43'::int8alias1)",
        ],
        "equivclass:403 plan mismatch:\n{p403}"
    );

    execute(s, "set session authorization regress_user_ectest");
    let p411 = plan_text(s, "select * from ec0 a, ec1 b where a.ff = b.ff and a.ff = 43::bigint::int8alias1");
    assert_eq!(
        p411.lines().map(str::trim).collect::<Vec<_>>(),
        [
            "Nested Loop",
            "->  Index Scan using ec0_pkey on ec0 a",
            "Index Cond: (ff = '43'::int8alias1)",
            "->  Index Scan using ec1_pkey on ec1 b",
            "Index Cond: (ff = a.ff)",
            "Filter: (f1 < '5'::int8alias1)",
        ],
        "equivclass:411 plan mismatch:\n{p411}"
    );
}

#[test]
fn correlated_subplans_are_not_pushed_into_gather() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main");
    let s = &mut s;

    // partition_prune:2076
    execute(s, "create table int4_tbl (f1 int4)");
    execute(s, "insert into int4_tbl values (0), (123456), (-123456), (2147483647), (-2147483647)");
    execute(s, "create table asptab (id int primary key) partition by range (id)");
    execute(s, "create table asptab0 partition of asptab for values from (0) to (1)");
    execute(s, "create table asptab1 partition of asptab for values from (1) to (2)");
    execute(s, "analyze int4_tbl");
    execute(s, "analyze asptab");

    let q2076 = "select * from (select exists (select 1 from int4_tbl tinner where f1 = touter.f1) as b from int4_tbl touter) ss, asptab where asptab.id > ss.b::int";
    let p_default = plan_text(s, q2076);
    assert!(!p_default.contains("Gather"), "correlated EXISTS SubPlan must not run inside Gather:\n{p_default}");

    enable_parallel(s);
    let p_parallel = plan_text(s, q2076);
    assert!(
        p_parallel.lines().next().is_some_and(|l| l.trim() == "Nested Loop"),
        "Gather must not wrap Nested Loop with correlated EXISTS SubPlan:\n{p_parallel}"
    );
}

#[test]
fn partitionwise_nonsplittable_aggregate_preserves_exact_rows() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "set enable_partitionwise_aggregate = on");
    execute(s, "set max_parallel_workers_per_gather = 2");
    execute(s, "set parallel_setup_cost = 0");
    execute(s, "set parallel_tuple_cost = 0");
    execute(s, "set min_parallel_table_scan_size = 0");

    execute(s, "CREATE TABLE pagg_tab_ml (a int, b int, c text) PARTITION BY RANGE(a)");
    execute(s, "CREATE TABLE pagg_tab_ml_p1 PARTITION OF pagg_tab_ml FOR VALUES FROM (0) TO (12)");
    execute(s, "CREATE TABLE pagg_tab_ml_p2 PARTITION OF pagg_tab_ml FOR VALUES FROM (12) TO (20) PARTITION BY LIST (c)");
    execute(s, "CREATE TABLE pagg_tab_ml_p2_s1 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0000', '0001', '0002')");
    execute(s, "CREATE TABLE pagg_tab_ml_p2_s2 PARTITION OF pagg_tab_ml_p2 FOR VALUES IN ('0003')");
    execute(s, "CREATE TABLE pagg_tab_ml_p3 (b int, c text, a int) PARTITION BY RANGE (b)");
    execute(s, "CREATE TABLE pagg_tab_ml_p3_s1 (c text, a int, b int)");
    execute(s, "CREATE TABLE pagg_tab_ml_p3_s2 PARTITION OF pagg_tab_ml_p3 FOR VALUES FROM (7) TO (10)");
    execute(s, "ALTER TABLE pagg_tab_ml_p3 ATTACH PARTITION pagg_tab_ml_p3_s1 FOR VALUES FROM (0) TO (7)");
    execute(s, "ALTER TABLE pagg_tab_ml ATTACH PARTITION pagg_tab_ml_p3 FOR VALUES FROM (20) TO (30)");
    execute(
        s,
        "INSERT INTO pagg_tab_ml SELECT i % 30, i % 10, to_char(i % 4, 'FM0000') FROM generate_series(0, 29999) i",
    );
    execute(s, "ANALYZE pagg_tab_ml");

    let got = seen(
        s,
        "SELECT a, sum(b), array_agg(distinct c)::text, count(*) FROM pagg_tab_ml GROUP BY a HAVING avg(b) < 3 ORDER BY 1, 2, 3",
    );
    assert_eq!(
        got,
        "0|0|{0000,0002}|1000; 1|1000|{0001,0003}|1000; 2|2000|{0000,0002}|1000; \
         10|0|{0000,0002}|1000; 11|1000|{0001,0003}|1000; 12|2000|{0000,0002}|1000; \
         20|0|{0000,0002}|1000; 21|1000|{0001,0003}|1000; 22|2000|{0000,0002}|1000"
    );
}
