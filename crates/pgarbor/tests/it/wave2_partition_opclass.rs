//! User-defined btree operator classes on partition keys and PG 18.7 partition pruning fixes.
//!
//! Standalone test file; register in `crates/pgarbor/tests/it/main.rs` as:
//! `mod wave2_partition_opclass;`
use std::cmp::Ordering;

use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_catalog::partition::{
    self, BoundPositions, KeyOrder, RangeDatum, ResolvedBound,
};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{Datum, TypeId};

fn lines(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|r| match &r[0] {
            Datum::Text(t) => t.to_string(),
            other => panic!("not text: {other:?}"),
        })
        .collect()
}

fn error(s: &mut Session, sql: &str) -> PgError {
    s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: expected error"))
}

fn rev_cmp(_proc: Oid, _coll: Oid, _ty: TypeId, a: &Datum, b: &Datum) -> Result<Ordering> {
    match (a, b) {
        (Datum::Int4(x), Datum::Int4(y)) => Ok(y.cmp(x)),
        _ => Err(PgError::internal("unexpected datum in rev_cmp")),
    }
}

fn abs_cmp(_proc: Oid, _coll: Oid, _ty: TypeId, a: &Datum, b: &Datum) -> Result<Ordering> {
    match (a, b) {
        (Datum::Int4(x), Datum::Int4(y)) => Ok(x.unsigned_abs().cmp(&y.unsigned_abs())),
        _ => Err(PgError::internal("unexpected datum in abs_cmp")),
    }
}

/// PG 18.7 `partition_prune` regression: `mc2pdmax` and `mc2pdmin` partial-key equality with trailing
/// `MAXVALUE` / `MINVALUE`.
#[test]
fn partial_key_equal_with_maxvalue_and_minvalue_matches_pg187() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE mc2pdmax (a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE mc2pdmax_default PARTITION OF mc2pdmax DEFAULT;
         CREATE TABLE mc2pdmax1 PARTITION OF mc2pdmax FOR VALUES FROM (13, 0) TO (19, MAXVALUE);",
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM mc2pdmax WHERE a = 19 AND b >= 5"),
        [
            "Seq Scan on mc2pdmax1 mc2pdmax",
            "  Filter: ((b >= 5) AND (a = 19))",
        ]
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM mc2pdmax WHERE a = 19"),
        [
            "Append",
            "  ->  Seq Scan on mc2pdmax1 mc2pdmax_1",
            "        Filter: (a = 19)",
            "  ->  Seq Scan on mc2pdmax_default mc2pdmax_2",
            "        Filter: (a = 19)",
        ]
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM mc2pdmax WHERE a >= 19 AND b >= 5"),
        [
            "Append",
            "  ->  Seq Scan on mc2pdmax1 mc2pdmax_1",
            "        Filter: ((a >= 19) AND (b >= 5))",
            "  ->  Seq Scan on mc2pdmax_default mc2pdmax_2",
            "        Filter: ((a >= 19) AND (b >= 5))",
        ]
    );

    execute(
        &mut s,
        "CREATE TABLE mc2pdmin (a int, b int) PARTITION BY RANGE (a, b);
         CREATE TABLE mc2pdmin_default PARTITION OF mc2pdmin DEFAULT;
         CREATE TABLE mc2pdmin1 PARTITION OF mc2pdmin FOR VALUES FROM (13, MINVALUE) TO (19, 5);",
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM mc2pdmin WHERE a = 13 AND b <= 7"),
        [
            "Seq Scan on mc2pdmin1 mc2pdmin",
            "  Filter: ((b <= 7) AND (a = 13))",
        ]
    );
    assert_eq!(
        lines(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM mc2pdmin WHERE a = 13"),
        [
            "Append",
            "  ->  Seq Scan on mc2pdmin1 mc2pdmin_1",
            "        Filter: (a = 13)",
            "  ->  Seq Scan on mc2pdmin_default mc2pdmin_2",
            "        Filter: (a = 13)",
        ]
    );
}

/// Creating a partitioned table with a custom btree operator class succeeds (matching PG 18.7),
/// a DEFAULT partition can hold and return rows without unsafe pruning, and non-default bounds
/// return honest 0A000 until DDL callers pass the executor comparator hook.
#[test]
fn custom_btree_opclass_partition_table_and_safe_default_routing() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION my_int4_sort(int4, int4) RETURNS int LANGUAGE sql
           AS $$ SELECT CASE WHEN $1 = $2 THEN 0 WHEN $1 > $2 THEN 1 ELSE -1 END; $$;
         CREATE OPERATOR CLASS test_int4_ops FOR TYPE int4 USING btree AS
           OPERATOR 1 < (int4, int4), OPERATOR 2 <= (int4, int4),
           OPERATOR 3 = (int4, int4), OPERATOR 4 >= (int4, int4),
           OPERATOR 5 > (int4, int4), FUNCTION 1 my_int4_sort(int4, int4);
         CREATE TABLE partkey_t (a int4) PARTITION BY RANGE (a test_int4_ops);
         CREATE TABLE partkey_d PARTITION OF partkey_t DEFAULT;
         INSERT INTO partkey_t VALUES (100), (200);",
    );
    assert_eq!(lines(&mut s, "SELECT a::text FROM partkey_t WHERE a = 100 ORDER BY a"), ["100"]);
    let err = error(&mut s, "CREATE TABLE partkey_t_1 PARTITION OF partkey_t FOR VALUES FROM (0) TO (1000)");
    assert_ne!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED, "custom opclass bound validation should be wired: {err:?}");
    assert_eq!(err.sqlstate, SqlState::CHECK_VIOLATION, "{err:?}");
    execute(
        &mut s,
        "DROP TABLE partkey_t;
         DROP OPERATOR CLASS test_int4_ops USING btree;
         DROP FUNCTION my_int4_sort(int4, int4);",
    );
}

/// `check_new_partition_bound_with` and `bound_accepts_with` obey custom comparator ordering
/// (reverse order and absolute-value equality), and never silently fall back to built-in order.
#[test]
fn partition_bound_checks_and_routing_use_custom_comparator() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("env");
    let rev_key = [KeyOrder { ty: TypeId::INT4, by: TypeId::INT4, collation: 0, cmp_proc: 20001 }];
    let pos = BoundPositions::default();
    let p1 = ResolvedBound::Range {
        lower: vec![RangeDatum::Value(Datum::Int4(100))],
        upper: vec![RangeDatum::Value(Datum::Int4(0))],
    };
    let p2 = ResolvedBound::Range {
        lower: vec![RangeDatum::Value(Datum::Int4(0))],
        upper: vec![RangeDatum::Value(Datum::Int4(-100))],
    };
    let empty_under_rev = ResolvedBound::Range {
        lower: vec![RangeDatum::Value(Datum::Int4(0))],
        upper: vec![RangeDatum::Value(Datum::Int4(100))],
    };
    let overlap = ResolvedBound::Range {
        lower: vec![RangeDatum::Value(Datum::Int4(50))],
        upper: vec![RangeDatum::Value(Datum::Int4(-50))],
    };
    partition::check_new_partition_bound_with(&env, &rev_key, "p1", &p1, &[], &pos, &mut rev_cmp)
        .expect("100..0 valid in reverse order");
    partition::check_new_partition_bound_with(
        &env,
        &rev_key,
        "p2",
        &p2,
        &[("p1".into(), p1.clone())],
        &pos,
        &mut rev_cmp,
    )
    .expect("0..-100 does not overlap 100..0 in reverse order");
    let err = partition::check_new_partition_bound_with(
        &env,
        &rev_key,
        "bad",
        &empty_under_rev,
        &[],
        &pos,
        &mut rev_cmp,
    )
    .expect_err("0..100 is empty in reverse order");
    assert_eq!(err.sqlstate, SqlState::INVALID_OBJECT_DEFINITION);
    let err = partition::check_new_partition_bound_with(
        &env,
        &rev_key,
        "lap",
        &overlap,
        &[("p1".into(), p1.clone())],
        &pos,
        &mut rev_cmp,
    )
    .expect_err("50..-50 overlaps 100..0 in reverse order");
    assert_eq!(err.message, "partition \"lap\" would overlap partition \"p1\"");
    // Without a callback, non-default cmp_proc returns 0A000 instead of falling back to built-in order.
    let err = partition::check_new_partition_bound(&env, &rev_key, "p1", &p1, &[], &pos)
        .expect_err("must refuse without comparator callback");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);

    assert!(partition::bound_accepts_with(&env, &rev_key, &p1, &[Datum::Int4(50)], &mut || Ok(0), &mut rev_cmp).unwrap());
    assert!(!partition::bound_accepts_with(&env, &rev_key, &p1, &[Datum::Int4(-1)], &mut || Ok(0), &mut rev_cmp).unwrap());
    assert!(partition::bound_accepts_with(&env, &rev_key, &p2, &[Datum::Int4(-1)], &mut || Ok(0), &mut rev_cmp).unwrap());

    let abs_key = [KeyOrder { ty: TypeId::INT4, by: TypeId::INT4, collation: 0, cmp_proc: 20002 }];
    let l1 = ResolvedBound::List(vec![Datum::Int4(3)]);
    let l2 = ResolvedBound::List(vec![Datum::Int4(-3)]);
    let err = partition::check_new_partition_bound_with(
        &env,
        &abs_key,
        "l2",
        &l2,
        &[("l1".into(), l1.clone())],
        &pos,
        &mut abs_cmp,
    )
    .expect_err("-3 overlaps 3 under abs_cmp");
    assert_eq!(err.message, "partition \"l2\" would overlap partition \"l1\"");
    assert!(partition::bound_accepts_with(&env, &abs_key, &l1, &[Datum::Int4(-3)], &mut || Ok(0), &mut abs_cmp).unwrap());
}

/// Generic plan EXPLAIN must not prune hash partitions using a fake hash `0` when the user-defined
/// extended hash function (PL/pgSQL) cannot be folded at planning time.
#[test]
fn generic_plan_explain_does_not_prune_with_unfoldable_hash_support_proc() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION dummy_hashint4(a int4, seed int8) RETURNS int8 AS
           $$ BEGIN RETURN (a + seed); END; $$ LANGUAGE plpgsql IMMUTABLE;
         CREATE OPERATOR CLASS custom_hash_ops FOR TYPE int4 USING hash AS
           OPERATOR 1 =, FUNCTION 2 dummy_hashint4(int4, int8);
         CREATE TABLE hp (a int4) PARTITION BY HASH (a custom_hash_ops);
         CREATE TABLE hp0 PARTITION OF hp FOR VALUES WITH (MODULUS 2, REMAINDER 0);
         CREATE TABLE hp1 PARTITION OF hp FOR VALUES WITH (MODULUS 2, REMAINDER 1);
         INSERT INTO hp VALUES (0), (1), (2), (3);
         PREPARE pq (int4) AS SELECT a::text FROM hp WHERE a = $1;
         SET plan_cache_mode = force_generic_plan;",
    );
    // With fake hash `0`, hash_combine64(0, 0) is odd (hp1), so pq(2) would wrongly prune hp0.
    let plan2 = lines(&mut s, "EXPLAIN (COSTS OFF) EXECUTE pq(2)").join("\n");
    assert!(plan2.contains("hp0") && !plan2.contains("hp1"), "{plan2}");
    assert_eq!(lines(&mut s, "EXECUTE pq(2)"), ["2"]);
    let plan1 = lines(&mut s, "EXPLAIN (COSTS OFF) EXECUTE pq(1)").join("\n");
    assert!(plan1.contains("hp1") && !plan1.contains("hp0"), "{plan1}");
    assert_eq!(lines(&mut s, "EXECUTE pq(1)"), ["1"]);
}
