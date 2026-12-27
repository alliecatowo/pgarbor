//! Wave 9 Lane 9g integration tests:
//! - `equivclass:165,188,236`: broken EC member ordering derives `ff = '42'::bigint` without duplicating `x1 = '42'::int8alias2`.
//! - `equivclass:499,520`: non-commutable user-defined merge/hash operators in FULL JOIN plan cleanly.
//! - `updatable_views:2759`: unique inner semi-join reduces to Hash Join on UPDATE (with EPQ safety via `recheck::Join::look_up_lost`).
//! - `returning:679,710`: rule-rewritten DML carries `tableoid`/`ctid` on target and `FROM` base tables.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn explain_text(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(line)) => Some(line),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup_equivclass_aliases(s: &mut Session) {
    execute(
        s,
        "create type int8alias1;
         create function int8alias1in(cstring) returns int8alias1
           strict immutable language internal as 'int8in';
         create function int8alias1out(int8alias1) returns cstring
           strict immutable language internal as 'int8out';
         create type int8alias1 (
             input = int8alias1in,
             output = int8alias1out,
             like = int8
         );
         create type int8alias2;
         create function int8alias2in(cstring) returns int8alias2
           strict immutable language internal as 'int8in';
         create function int8alias2out(int8alias2) returns cstring
           strict immutable language internal as 'int8out';
         create type int8alias2 (
             input = int8alias2in,
             output = int8alias2out,
             like = int8
         );
         create cast (int8 as int8alias1) without function;
         create cast (int8 as int8alias2) without function;
         create cast (int8alias1 as int8) without function;
         create cast (int8alias2 as int8) without function;
         create function int8alias1eq(int8alias1, int8alias1) returns bool
           strict immutable language internal as 'int8eq';
         create operator = (
             procedure = int8alias1eq,
             leftarg = int8alias1, rightarg = int8alias1,
             commutator = =,
             restrict = eqsel, join = eqjoinsel,
             merges
         );
         alter operator family integer_ops using btree add
           operator 3 = (int8alias1, int8alias1);
         create function int8alias2eq(int8alias2, int8alias2) returns bool
           strict immutable language internal as 'int8eq';
         create operator = (
             procedure = int8alias2eq,
             leftarg = int8alias2, rightarg = int8alias2,
             commutator = =,
             restrict = eqsel, join = eqjoinsel,
             merges
         );
         alter operator family integer_ops using btree add
           operator 3 = (int8alias2, int8alias2);
         create function int8alias1eq(int8, int8alias1) returns bool
           strict immutable language internal as 'int8eq';
         create operator = (
             procedure = int8alias1eq,
             leftarg = int8, rightarg = int8alias1,
             restrict = eqsel, join = eqjoinsel,
             merges
         );
         alter operator family integer_ops using btree add
           operator 3 = (int8, int8alias1);
         create function int8alias1eq(int8alias1, int8alias2) returns bool
           strict immutable language internal as 'int8eq';
         create operator = (
             procedure = int8alias1eq,
             leftarg = int8alias1, rightarg = int8alias2,
             restrict = eqsel, join = eqjoinsel,
             merges
         );
         alter operator family integer_ops using btree add
           operator 3 = (int8alias1, int8alias2);",
    );
}

#[test]
fn broken_ec_derives_bigint_const_without_duplicate_alias_filter() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    setup_equivclass_aliases(&mut s);
    execute(
        &mut s,
        "create table ec1 (ff int8 primary key, f1 int8alias1, f2 int8alias2);
         create table ec2 (xf int8 primary key, x1 int8alias1, x2 int8alias2);
         set enable_hashjoin = off;
         set enable_mergejoin = off;",
    );

    let p165 = explain_text(
        &mut s,
        "explain (costs off) select * from ec1, ec2 where ff = x1 and '42'::int8 = x1",
    );
    assert!(p165.contains("Index Cond: (ff = '42'::bigint)"), "expected ff = '42'::bigint:\n{p165}");
    assert!(p165.contains("Join Filter: (ec1.ff = ec2.x1)"), "expected Join Filter:\n{p165}");

    let p188 = explain_text(
        &mut s,
        "explain (costs off) select * from ec1, ec2 where ff = x1 and x1 = '42'::int8alias2",
    );
    assert!(p188.contains("Filter: (x1 = '42'::int8alias2)"), "expected single filter:\n{p188}");
    assert!(!p188.contains("AND (x1 = '42'::int8alias2)"), "unexpected duplicate filter:\n{p188}");
}

#[test]
fn non_commutable_full_join_operator_plans_cleanly() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    setup_equivclass_aliases(&mut s);
    execute(
        &mut s,
        "create table tbl_nocom(a int8, b int8alias1);
         set enable_hashjoin to off;
         set enable_mergejoin to on;",
    );
    let plan = explain_text(
        &mut s,
        "explain (costs off) select * from tbl_nocom t1 full join tbl_nocom t2 on t2.a = t1.b",
    );
    assert!(plan.contains("Merge Full Join"), "expected Merge Full Join:\n{plan}");

    execute(
        &mut s,
        "alter operator = (int8, int8alias1) set (hashes);
         alter operator family integer_ops using hash add
           operator 1 = (int8, int8alias1);
         create function hashint8alias1(int8alias1) returns int
           strict immutable language internal as 'hashint8';
         alter operator family integer_ops using hash add
           function 1 hashint8alias1(int8alias1);
         set enable_hashjoin to on;
         set enable_mergejoin to off;",
    );
    let hash_plan = explain_text(
        &mut s,
        "explain (costs off) select * from tbl_nocom t1 full join tbl_nocom t2 on t2.a = t1.b",
    );
    assert!(hash_plan.contains("Full Join"), "expected Full Join plan without error:\n{hash_plan}");
}

#[test]
fn update_unique_inner_semijoin_reduces_to_hash_join() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE base_tbl (a int);
         CREATE TABLE ref_tbl (a int PRIMARY KEY);
         INSERT INTO ref_tbl SELECT * FROM generate_series(1, 10);
         CREATE VIEW rw_view1 AS
           SELECT * FROM base_tbl b
           WHERE EXISTS (SELECT 1 FROM ref_tbl r WHERE r.a = b.a)
           WITH CHECK OPTION;
         INSERT INTO rw_view1 VALUES (5);",
    );
    let plan = explain_text(&mut s, "EXPLAIN (costs off) UPDATE rw_view1 SET a = a + 5");
    assert!(plan.contains("->  Hash Join"), "expected Hash Join instead of Hash Semi Join:\n{plan}");
    assert!(!plan.contains("Hash Semi Join"), "unexpected Hash Semi Join:\n{plan}");
}

#[test]
fn rule_rewritten_dml_preserves_target_and_from_identities() {
    let db = Database::in_memory().expect("create db");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TEMP TABLE foo (f1 int, f2 text, f3 int, f4 bigint);
         CREATE TEMP TABLE foochild (fc int) INHERITS (foo);
         DROP TABLE foochild;
         CREATE RULE foo_del_rule AS ON DELETE TO foo DO INSTEAD
           UPDATE foo SET f2 = f2 || ' (deleted)', f3 = -1, f4 = -1 WHERE f1 = OLD.f1 RETURNING *;",
    );
    let plan = explain_text(
        &mut s,
        "EXPLAIN (verbose, costs off) DELETE FROM foo WHERE f1 = 4 RETURNING old.*, new.*, *",
    );
    assert!(plan.contains("foo_1.tableoid"), "expected target tableoid:\n{plan}");
    assert!(plan.contains("foo_2.tableoid"), "expected source tableoid:\n{plan}");
    assert!(plan.contains("foo_2.ctid"), "expected source ctid:\n{plan}");
}
