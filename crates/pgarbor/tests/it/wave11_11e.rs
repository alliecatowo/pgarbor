//! Wave 11 Lane 11e integration tests:
//! 1. `with:2750,2783,3005`: interleaved streaming for data-modifying CTE `INSERT` + `UPDATE`.
//! 2. `join:1823,1838`: `MergeJoin` `RIGHT [OUTER] JOIN` preserves trailing NULL right keys after equal groups.
//! 3. `equivclass:233,304,340,369` (plus `210` guard):
//!    - avoids redundant parameterized EC join qual when the inner rel already has a constant qual from the same EC;
//!    - flattens nested projected `UNION ALL` into a single 3-branch `Merge Append` over expression indexes.
use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn explain(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.clone(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ints(s: &mut Session, sql: &str) -> Vec<i32> {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Int4(v) => *v,
            other => panic!("expected Int4, got {other:?}"),
        })
        .collect()
}

fn setup_equivclass(s: &mut Session) {
    execute(
        s,
        "create type int8alias1; \
         create function int8alias1in(cstring) returns int8alias1 strict immutable language internal as 'int8in'; \
         create function int8alias1out(int8alias1) returns cstring strict immutable language internal as 'int8out'; \
         create type int8alias1 (input = int8alias1in, output = int8alias1out, like = int8); \
         create type int8alias2; \
         create function int8alias2in(cstring) returns int8alias2 strict immutable language internal as 'int8in'; \
         create function int8alias2out(int8alias2) returns cstring strict immutable language internal as 'int8out'; \
         create type int8alias2 (input = int8alias2in, output = int8alias2out, like = int8); \
         create cast (int8 as int8alias1) without function; \
         create cast (int8 as int8alias2) without function; \
         create cast (int8alias1 as int8) without function; \
         create cast (int8alias2 as int8) without function; \
         create function int8alias1eq(int8alias1, int8alias1) returns bool strict immutable language internal as 'int8eq'; \
         create operator = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias1, commutator = =, restrict = eqsel, join = eqjoinsel, merges); \
         alter operator family integer_ops using btree add operator 3 = (int8alias1, int8alias1); \
         create function int8alias2eq(int8alias2, int8alias2) returns bool strict immutable language internal as 'int8eq'; \
         create operator = (procedure = int8alias2eq, leftarg = int8alias2, rightarg = int8alias2, commutator = =, restrict = eqsel, join = eqjoinsel, merges); \
         alter operator family integer_ops using btree add operator 3 = (int8alias2, int8alias2); \
         create function int8alias1eq(int8, int8alias1) returns bool strict immutable language internal as 'int8eq'; \
         create operator = (procedure = int8alias1eq, leftarg = int8, rightarg = int8alias1, restrict = eqsel, join = eqjoinsel, merges); \
         alter operator family integer_ops using btree add operator 3 = (int8, int8alias1); \
         create function int8alias1eq(int8alias1, int8alias2) returns bool strict immutable language internal as 'int8eq'; \
         create operator = (procedure = int8alias1eq, leftarg = int8alias1, rightarg = int8alias2, restrict = eqsel, join = eqjoinsel, merges); \
         alter operator family integer_ops using btree add operator 3 = (int8alias1, int8alias2); \
         create function int8alias1lt(int8alias1, int8alias1) returns bool strict immutable language internal as 'int8lt'; \
         create operator < (procedure = int8alias1lt, leftarg = int8alias1, rightarg = int8alias1); \
         alter operator family integer_ops using btree add operator 1 < (int8alias1, int8alias1); \
         create function int8alias1cmp(int8, int8alias1) returns int strict immutable language internal as 'btint8cmp'; \
         alter operator family integer_ops using btree add function 1 int8alias1cmp (int8, int8alias1); \
         create table ec1 (ff int8 primary key, f1 int8alias1, f2 int8alias2); \
         create table ec2 (xf int8 primary key, x1 int8alias1, x2 int8alias2); \
         create unique index ec1_expr1 on ec1((ff + 1)); \
         create unique index ec1_expr2 on ec1((ff + 2 + 1)); \
         create unique index ec1_expr3 on ec1((ff + 3 + 1)); \
         create unique index ec1_expr4 on ec1((ff + 4)); \
         set enable_hashjoin = off; \
         set enable_mergejoin = off",
    );
}

#[test]
fn with_forward_ref_cte_interleaves_insert_and_update_order() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE y (a int); INSERT INTO y SELECT generate_series(11, 21)");
    let got_cte = ints(
        &mut s,
        "WITH RECURSIVE t AS ( \
           INSERT INTO y SELECT a+5 FROM t2 WHERE a > 5 RETURNING * \
         ), t2 AS ( \
           UPDATE y SET a=a-11 RETURNING * \
         ) SELECT * FROM t UNION ALL SELECT * FROM t2",
    );
    assert_eq!(got_cte, vec![11, 12, 13, 14, 15, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    assert_eq!(
        ints(&mut s, "SELECT * FROM y"),
        vec![0, 1, 2, 3, 4, 5, 6, 11, 7, 12, 8, 13, 9, 14, 10, 15]
    );
    execute(
        &mut s,
        "CREATE RULE y_rule AS ON DELETE TO y DO INSTEAD INSERT INTO y VALUES(42) RETURNING *",
    );
    assert_eq!(ints(&mut s, "WITH t AS (DELETE FROM y RETURNING *) SELECT * FROM t"), vec![42]);
    assert_eq!(
        ints(&mut s, "SELECT * FROM y"),
        vec![0, 1, 2, 3, 4, 5, 6, 11, 7, 12, 8, 13, 9, 14, 10, 15, 42]
    );
}

#[test]
fn merge_right_join_emits_trailing_null_right_keys_last() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE j1_tbl (i integer, j integer, t text); \
         CREATE TABLE j2_tbl (i integer, k integer); \
         INSERT INTO j1_tbl VALUES \
           (1, 4, 'one'), (2, 3, 'two'), (3, 2, 'three'), (4, 1, 'four'), \
           (5, 0, 'five'), (6, 6, 'six'), (7, 7, 'seven'), (8, 8, 'eight'), \
           (0, NULL, 'zero'), (NULL, NULL, 'null'), (NULL, 0, 'zero'); \
         INSERT INTO j2_tbl VALUES \
           (1, -1), (2, 2), (3, -3), (2, 4), (5, -5), (5, -5), \
           (0, NULL), (NULL, NULL), (NULL, 0)",
    );
    let expected = vec![
        vec![Datum::Int4(0), Datum::Null, Datum::Text("zero".into()), Datum::Null],
        vec![Datum::Int4(1), Datum::Int4(4), Datum::Text("one".into()), Datum::Int4(-1)],
        vec![Datum::Int4(2), Datum::Int4(3), Datum::Text("two".into()), Datum::Int4(2)],
        vec![Datum::Int4(2), Datum::Int4(3), Datum::Text("two".into()), Datum::Int4(4)],
        vec![Datum::Int4(3), Datum::Int4(2), Datum::Text("three".into()), Datum::Int4(-3)],
        vec![Datum::Int4(5), Datum::Int4(0), Datum::Text("five".into()), Datum::Int4(-5)],
        vec![Datum::Int4(5), Datum::Int4(0), Datum::Text("five".into()), Datum::Int4(-5)],
        vec![Datum::Null, Datum::Null, Datum::Null, Datum::Null],
        vec![Datum::Null, Datum::Null, Datum::Null, Datum::Int4(0)],
    ];
    assert_eq!(rows(&mut s, "SELECT * FROM j1_tbl RIGHT OUTER JOIN j2_tbl USING (i)"), expected);
    assert_eq!(rows(&mut s, "SELECT * FROM j1_tbl RIGHT JOIN j2_tbl USING (i)"), expected);
}

#[test]
fn equivclass_broken_const_and_flattened_merge_append() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    setup_equivclass(&mut s);

    // equivclass:210 guard: inner rel has no const qual from the broken EC, so keep parameterized Index Cond.
    let p210 = explain(
        &mut s,
        "explain (costs off) select * from ec1, ec2 where ff = x1 and x1 = '42'::int8alias2",
    );
    assert!(p210.contains("Index Cond: (ff = ec2.x1)"), "{p210}");

    // equivclass:233: inner branches already have `= '42'::bigint`, so join qual stays as Join Filter.
    let p233 = explain(
        &mut s,
        "explain (costs off) \
         select * from ec1, \
           (select ff + 1 as x from \
              (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
            union all select ff + 4 as x from ec1) as ss1 \
         where ss1.x = ec1.f1 and ec1.ff = 42::int8 and ec1.ff = ec1.f1",
    );
    assert!(p233.contains("Join Filter: ((((ec1_1.ff + 2) + 1)) = ec1.f1)"), "{p233}");
    assert!(p233.contains("Index Cond: (((ff + 2) + 1) = '42'::bigint)"), "{p233}");
    assert!(p233.contains("Index Cond: (((ff + 3) + 1) = '42'::bigint)"), "{p233}");
    assert!(p233.contains("Index Cond: ((ff + 4) = '42'::bigint)"), "{p233}");
    assert!(!p233.contains("= ec1.f1))"), "{p233}");

    // equivclass:304: single 3-branch Merge Append over ec1_expr2, ec1_expr3, ec1_expr4 on both sides.
    execute(&mut s, "set enable_mergejoin = on; set enable_nestloop = off");
    let p304 = explain(
        &mut s,
        "explain (costs off) \
         select * from ec1, \
           (select ff + 1 as x from \
              (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
            union all select ff + 4 as x from ec1) as ss1, \
           (select ff + 1 as x from \
              (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
            union all select ff + 4 as x from ec1) as ss2 \
         where ss1.x = ec1.f1 and ss1.x = ss2.x and ec1.ff = 42::int8",
    );
    assert_eq!(p304.matches("Merge Append").count(), 2, "{p304}");
    assert_eq!(p304.matches("Index Scan using ec1_expr2").count(), 2, "{p304}");
    assert_eq!(p304.matches("Index Scan using ec1_expr3").count(), 2, "{p304}");
    assert_eq!(p304.matches("Index Scan using ec1_expr4").count(), 2, "{p304}");
    assert!(!p304.contains("->  Result"), "{p304}");

    // equivclass:340 & 369: after dropping ec1_expr3, non-broken EC keeps Index Cond on ec1_expr2/4
    // and Merge Join uses a 3-branch Merge Append with Sort -> Seq Scan for the middle branch.
    execute(&mut s, "set enable_nestloop = on; set enable_mergejoin = off; drop index ec1_expr3");
    let p340 = explain(
        &mut s,
        "explain (costs off) \
         select * from ec1, \
           (select ff + 1 as x from \
              (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
            union all select ff + 4 as x from ec1) as ss1 \
         where ss1.x = ec1.f1 and ec1.ff = 42::int8",
    );
    assert!(p340.contains("Index Cond: (((ff + 2) + 1) = ec1.f1)"), "{p340}");
    assert!(p340.contains("Index Cond: ((ff + 4) = ec1.f1)"), "{p340}");

    execute(&mut s, "set enable_mergejoin = on; set enable_nestloop = off");
    let p369 = explain(
        &mut s,
        "explain (costs off) \
         select * from ec1, \
           (select ff + 1 as x from \
              (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
            union all select ff + 4 as x from ec1) as ss1 \
         where ss1.x = ec1.f1 and ec1.ff = 42::int8",
    );
    assert_eq!(p369.matches("Merge Append").count(), 1, "{p369}");
    assert!(p369.contains("Index Scan using ec1_expr2"), "{p369}");
    assert!(p369.contains("Sort Key: (((ec1_2.ff + 3) + 1))"), "{p369}");
    assert!(p369.contains("Index Scan using ec1_expr4"), "{p369}");
    assert!(!p369.contains("->  Result"), "{p369}");
}
