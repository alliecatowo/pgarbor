//! Integration tests for Wave 10 Lane 10f:
//! - `rule_rewrite.rs`: target vs `OLD` alias numbering on `DELETE -> UPDATE` rules
//!   (`updatable_views:3187`, `returning:682`) while preserving `returning:710`.
//! - `explain.rs`: `dml_scan_output` / `member_dml_output` for inherited `UPDATE` over `Append`
//!   (`updatable_views:3280,3293,3327,3340`, `inherit:2040`), `dml_join_output` / view target
//!   `Output:` for `INSTEAD OF` triggered views (`returning:782`), `Sort -> Result -> Append`
//!   (`inherit:1667`), and `Merge Append` resjunk sort expression `Output:` (`inherit:1722`).
//! - `createplan.rs`: `common_key_type` / `can_compare` for user binary-coercible alias types
//!   (`equivclass:502,525`).

use crate::support::{execute, seen, session};
use pgarbor::Database;

fn explain_lines(s: &mut pgarbor::Session, sql: &str) -> String {
    let mut out = Vec::new();
    for row in crate::support::rows(s, sql) {
        if let Some(d) = row.first() {
            match d {
                pgarbor_types::Datum::Text(t) => out.push(t.clone()),
                other => out.push(format!("{other:?}")),
            }
        }
    }
    out.join("\n")
}

#[test]
fn rule_rewrite_delete_to_update_alias_order_matches_pg187() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE base_tbl(id int PRIMARY KEY, data text, deleted boolean)");
    execute(&mut s, "INSERT INTO base_tbl VALUES (1, 'Row 1', false), (2, 'Row 2', true)");
    execute(
        &mut s,
        "CREATE RULE base_tbl_del_rule AS ON DELETE TO base_tbl DO INSTEAD UPDATE base_tbl SET deleted = true WHERE id = old.id",
    );
    execute(
        &mut s,
        "CREATE VIEW rw_view1 WITH (security_barrier=true) AS SELECT id, data FROM base_tbl WHERE NOT deleted",
    );
    let plan = explain_lines(&mut s, "EXPLAIN (costs off) DELETE FROM rw_view1 WHERE id = 1");
    assert!(plan.contains("Update on base_tbl base_tbl_1"), "unexpected plan:\n{plan}");
    let outer_pos = plan.find("base_tbl_1").unwrap();
    let filter_pos = plan.find("Filter: (NOT deleted)").unwrap();
    assert!(outer_pos < filter_pos, "expected target base_tbl_1 before filtered OLD scan:\n{plan}");

    execute(&mut s, "DELETE FROM rw_view1 WHERE id = 1");
    assert_eq!(seen(&mut s, "SELECT id, deleted FROM base_tbl WHERE id = 1"), "1|t");
}

#[test]
fn inherited_update_output_lists_tableoid_and_ctid_without_changing_execution() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t1 (a int, b int, c text)");
    execute(&mut s, "CREATE TABLE t11 (d text) INHERITS (t1)");
    execute(&mut s, "CREATE INDEX t1_a_idx ON t1(a)");
    execute(&mut s, "CREATE INDEX t11_a_idx ON t11(a)");
    execute(&mut s, "INSERT INTO t1 SELECT i, i, 't1' FROM generate_series(1, 10) g(i)");
    execute(&mut s, "INSERT INTO t11 SELECT i, i, 't11', 'd' FROM generate_series(1, 10) g(i)");
    execute(&mut s, "CREATE VIEW v1 AS SELECT * FROM t1 WHERE a > 5");

    let plan_const = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE v1 SET a = 100 WHERE a < 7 AND a != 6");
    assert!(plan_const.contains("Output: 100, t1.tableoid, t1.ctid"), "unexpected const plan:\n{plan_const}");
    assert!(plan_const.contains("Output: t1_1.tableoid, t1_1.ctid"), "unexpected parent scan:\n{plan_const}");
    assert!(plan_const.contains("Output: t1_2.tableoid, t1_2.ctid"), "unexpected child scan:\n{plan_const}");
    assert!(!plan_const.contains("ROW("), "unexpected ROW() in EXPLAIN:\n{plan_const}");

    let plan_expr = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) UPDATE v1 SET a = a + 1 WHERE a = 8");
    assert!(plan_expr.contains("Output: (t1.a + 1), t1.tableoid, t1.ctid"), "unexpected expr plan:\n{plan_expr}");
    assert!(plan_expr.contains("Output: t1_1.a, t1_1.tableoid, t1_1.ctid"), "unexpected parent scan:\n{plan_expr}");
    assert!(plan_expr.contains("Output: t1_2.a, t1_2.tableoid, t1_2.ctid"), "unexpected child scan:\n{plan_expr}");

    execute(&mut s, "UPDATE v1 SET a = a + 1 WHERE a = 8");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM t1 WHERE b = 8 AND a = 9"), "2");
}

#[test]
fn merge_append_and_sort_append_expression_outputs_match_pg187() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE matest0 (id serial PRIMARY KEY, name text)");
    execute(&mut s, "CREATE TABLE matest1 (id integer PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE TABLE matest2 (id integer PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE TABLE matest3 (id integer PRIMARY KEY) INHERITS (matest0)");
    execute(&mut s, "CREATE INDEX matest0i ON matest0 ((1 - id))");
    execute(&mut s, "CREATE INDEX matest1i ON matest1 ((1 - id))");
    execute(&mut s, "CREATE INDEX matest3i ON matest3 ((1 - id))");
    execute(&mut s, "INSERT INTO matest1 (name) VALUES ('Test 1'), ('Test 2')");
    execute(&mut s, "INSERT INTO matest2 (name) VALUES ('Test 3'), ('Test 4')");
    execute(&mut s, "INSERT INTO matest3 (name) VALUES ('Test 5'), ('Test 6')");

    execute(&mut s, "SET enable_indexscan = off");
    let sort_plan = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM matest0 ORDER BY 1 - id");
    assert!(sort_plan.contains("->  Result"), "expected Result above Append:\n{sort_plan}");
    assert!(sort_plan.contains("Output: matest0.id, matest0.name, (1 - matest0.id)"), "unexpected Result output:\n{sort_plan}");
    assert!(!sort_plan.contains("->  Result\n         Output: matest0.id, matest0.name, ((1 - matest0.id))"), "unexpected double parens on Result:\n{sort_plan}");
    execute(&mut s, "RESET enable_indexscan");

    execute(&mut s, "SET enable_seqscan = off");
    execute(&mut s, "SET enable_parallel_append = off");
    let merge_plan = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM matest0 ORDER BY 1 - id");
    assert!(merge_plan.contains("Output: matest0_1.id, matest0_1.name, (1 - matest0_1.id)"), "unexpected matest0_1:\n{merge_plan}");
    assert!(merge_plan.contains("Output: matest0_2.id, matest0_2.name, (1 - matest0_2.id)"), "unexpected matest0_2:\n{merge_plan}");
    assert!(merge_plan.contains("Output: matest0_3.id, matest0_3.name, ((1 - matest0_3.id))"), "unexpected Sort output:\n{merge_plan}");
    assert!(merge_plan.contains("Output: matest0_3.id, matest0_3.name, (1 - matest0_3.id)"), "unexpected Seq Scan output:\n{merge_plan}");
    assert!(merge_plan.contains("Output: matest0_4.id, matest0_4.name, (1 - matest0_4.id)"), "unexpected matest0_4:\n{merge_plan}");
    execute(&mut s, "RESET enable_seqscan");
    execute(&mut s, "RESET enable_parallel_append");
}

#[test]
fn equivclass_non_commutable_alias_merge_and_hash_full_join() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE int8alias1");
    execute(&mut s, "CREATE FUNCTION int8alias1in(cstring) RETURNS int8alias1 STRICT IMMUTABLE LANGUAGE internal AS 'int8in'");
    execute(&mut s, "CREATE FUNCTION int8alias1out(int8alias1) RETURNS cstring STRICT IMMUTABLE LANGUAGE internal AS 'int8out'");
    execute(&mut s, "CREATE TYPE int8alias1 (input = int8alias1in, output = int8alias1out, like = int8)");
    execute(&mut s, "CREATE CAST (int8 AS int8alias1) WITHOUT FUNCTION");
    execute(&mut s, "CREATE CAST (int8alias1 AS int8) WITHOUT FUNCTION");
    execute(&mut s, "CREATE FUNCTION int8alias1eq(int8alias1, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8eq'");
    execute(&mut s, "CREATE OPERATOR = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias1, commutator = =, merges, hashes)");
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int8alias1, int8alias1)");
    execute(&mut s, "CREATE FUNCTION int8alias1eq(int8, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8eq'");
    execute(&mut s, "CREATE OPERATOR = (procedure = int8alias1eq, leftarg = int8, rightarg = int8alias1, merges)");
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 3 = (int8, int8alias1)");
    execute(&mut s, "CREATE FUNCTION int8alias1lt(int8alias1, int8alias1) RETURNS bool STRICT IMMUTABLE LANGUAGE internal AS 'int8lt'");
    execute(&mut s, "CREATE OPERATOR < (procedure = int8alias1lt, leftarg = int8alias1, rightarg = int8alias1)");
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING btree ADD OPERATOR 1 < (int8alias1, int8alias1)");
    execute(&mut s, "CREATE FUNCTION int8alias1cmp(int8, int8alias1) RETURNS int STRICT IMMUTABLE LANGUAGE internal AS 'btint8cmp'");
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING btree ADD FUNCTION 1 int8alias1cmp (int8, int8alias1)");
    execute(&mut s, "CREATE TABLE tbl_nocom(a int8, b int8alias1)");
    execute(&mut s, "INSERT INTO tbl_nocom VALUES (1, '2'::int8alias1), (2, '3'::int8alias1)");

    execute(&mut s, "SET enable_hashjoin = off");
    execute(&mut s, "SET enable_mergejoin = on");
    let merge_plan = explain_lines(&mut s, "EXPLAIN (costs off) SELECT * FROM tbl_nocom t1 FULL JOIN tbl_nocom t2 ON t2.a = t1.b");
    assert!(merge_plan.contains("Merge Cond: (t2.a = t1.b)"), "unexpected merge plan:\n{merge_plan}");
    assert!(merge_plan.contains("Sort Key: t1.b USING <"), "expected USING < on alias sort key:\n{merge_plan}");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM tbl_nocom t1 FULL JOIN tbl_nocom t2 ON t2.a = t1.b"), "3");

    execute(&mut s, "ALTER OPERATOR = (int8, int8alias1) SET (hashes)");
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING hash ADD OPERATOR 1 = (int8, int8alias1)");
    execute(&mut s, "CREATE FUNCTION hashint8alias1(int8alias1) RETURNS int STRICT IMMUTABLE LANGUAGE internal AS 'hashint8'");
    execute(&mut s, "ALTER OPERATOR FAMILY integer_ops USING hash ADD FUNCTION 1 hashint8alias1(int8alias1)");
    execute(&mut s, "SET enable_hashjoin = on");
    execute(&mut s, "SET enable_mergejoin = off");
    let hash_plan = explain_lines(&mut s, "EXPLAIN (costs off) SELECT * FROM tbl_nocom t1 FULL JOIN tbl_nocom t2 ON t2.a = t1.b");
    assert!(hash_plan.contains("Hash Cond: (t2.a = t1.b)"), "unexpected hash plan:\n{hash_plan}");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM tbl_nocom t1 FULL JOIN tbl_nocom t2 ON t2.a = t1.b"), "3");
}

#[test]
fn sort_append_result_only_for_inheritance_not_partitioned_appends() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "SET enable_partitionwise_join = on");
    execute(&mut s, "CREATE TABLE matest0 (id int, name text)");
    execute(&mut s, "CREATE TABLE matest1 () INHERITS (matest0)");
    execute(&mut s, "SET enable_indexscan = off");
    let inh_plan = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM matest0 ORDER BY 1 - id");
    assert!(inh_plan.contains("->  Result\n") && inh_plan.contains("->  Append"), "expected Result -> Append for INHERITS:\n{inh_plan}");
    execute(&mut s, "RESET enable_indexscan");

    execute(&mut s, "CREATE TABLE p1 (a int, b int) PARTITION BY RANGE(a)");
    execute(&mut s, "CREATE TABLE p1_1 PARTITION OF p1 FOR VALUES FROM (0) TO (100)");
    execute(&mut s, "CREATE TABLE p1_2 PARTITION OF p1 FOR VALUES FROM (100) TO (200)");
    let part_plan = explain_lines(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT p1.a FROM p1 ORDER BY 1 - p1.a");
    assert!(part_plan.contains("->  Append"), "expected Append for partitioned table:\n{part_plan}");
    assert!(!part_plan.contains("Result"), "unexpected Result above partitioned table Append:\n{part_plan}");

    execute(&mut s, "CREATE TABLE p3 (a int, b int, c int) PARTITION BY RANGE(((a + b) / 2))");
    execute(&mut s, "CREATE TABLE p3_1 PARTITION OF p3 FOR VALUES FROM (0) TO (100)");
    execute(&mut s, "CREATE TABLE p3_2 PARTITION OF p3 FOR VALUES FROM (100) TO (200)");
    execute(&mut s, "SET enable_incremental_sort = off");
    execute(&mut s, "SET enable_mergejoin = off");
    let pwj_plan = explain_lines(
        &mut s,
        "EXPLAIN (COSTS OFF) SELECT p1.a, p3.a + p3.b FROM p1 JOIN p3 ON p1.a = (p3.a + p3.b) / 2 ORDER BY p1.a, p3.a + p3.b",
    );
    assert!(pwj_plan.contains("Sort\n") && pwj_plan.contains("->  Append"), "expected Sort -> partitionwise Append:\n{pwj_plan}");
    assert!(!pwj_plan.contains("Result"), "unexpected Result above partitionwise join Append:\n{pwj_plan}");
}
