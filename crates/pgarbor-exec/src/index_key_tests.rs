//! Unit tests for `index_key`.
use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use crate::tabledesc::IdxKeyDesc;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;
use std::cell::Cell;

const TEST_OID: Oid = 16400;

/// One int4 key column: `(value, desc, nulls_first)`; a `None` value is NULL.
type Col = (Option<i32>, bool, bool);

/// Hand-encoded entry key (module docs): `[oid]`, then per column the NULL tag or `0x80` + int4
/// body (sign bit flipped, bitwise inverted for DESC), then the optional rowid suffix.
fn hand_key(oid: Oid, cols: &[Col], rowid: Option<u64>) -> Vec<u8> {
    let mut k = oid.to_be_bytes().to_vec();
    for (v, desc, nulls_first) in cols {
        match v {
            None => k.push(if *nulls_first { 0x00 } else { 0xFF }),
            Some(x) => {
                let mut body = ((*x as u32) ^ 0x8000_0000).to_be_bytes();
                if *desc {
                    for b in body.iter_mut() {
                        *b = !*b;
                    }
                }
                k.push(0x80);
                k.extend_from_slice(&body);
            }
        }
    }
    if let Some(r) = rowid {
        k.extend_from_slice(&r.to_be_bytes());
    }
    k
}

fn in_interval(iv: &KeyInterval, key: &[u8]) -> bool {
    let after_start = match &iv.start {
        Bound::Included(s) => key >= s.as_slice(),
        Bound::Excluded(s) => key > s.as_slice(),
        Bound::Unbounded => true,
    };
    let before_end = match &iv.end {
        Bound::Included(e) => key <= e.as_slice(),
        Bound::Excluded(e) => key < e.as_slice(),
        Bound::Unbounded => true,
    };
    after_start && before_end
}

/// SQL meaning of `v` against the bounds (NULL never matches a range).
fn sql_matches(v: Option<i32>, lower: Option<(i32, bool)>, upper: Option<(i32, bool)>) -> bool {
    let x = match v {
        Some(x) => x,
        None => return false,
    };
    let lo = match lower {
        None => true,
        Some((b, true)) => x >= b,
        Some((b, false)) => x > b,
    };
    let hi = match upper {
        None => true,
        Some((b, true)) => x <= b,
        Some((b, false)) => x < b,
    };
    lo && hi
}

fn scan_interval(
    env: &dyn TypeEnv,
    desc: bool,
    nulls_first: bool,
    lower: Option<(i32, bool)>,
    upper: Option<(i32, bool)>,
) -> Result<Option<KeyInterval>> {
    let col = KeyColumn { ty: TypeId::INT4, desc, nulls_first, collation: 0 };
    let lo_d = lower.map(|(v, inc)| (Datum::Int4(v), inc));
    let up_d = upper.map(|(v, inc)| (Datum::Int4(v), inc));
    let lo = lo_d.as_ref().map(|(d, inc)| (d, *inc));
    let up = up_d.as_ref().map(|(d, inc)| (d, *inc));
    interval_for_bounds(env, TEST_OID, std::slice::from_ref(&col), &[], lo, up)
}

#[test]
fn single_column_intervals_match_sql_semantics() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let bounds: [Option<(i32, bool)>; 5] =
        [None, Some((5, true)), Some((5, false)), Some((9, true)), Some((9, false))];
    let values: Vec<Option<i32>> = (-3..=12).map(Some).chain(std::iter::once(None)).collect();
    for &desc in &[false, true] {
        for &nulls_first in &[false, true] {
            for &lower in &bounds {
                for &upper in &bounds {
                    let iv = scan_interval(&env, desc, nulls_first, lower, upper)?;
                    for (i, &v) in values.iter().enumerate() {
                        // With and without the rowid suffix (non-unique vs unique entries).
                        for rowid in [Some(1000 + i as u64), None] {
                            let key = hand_key(TEST_OID, &[(v, desc, nulls_first)], rowid);
                            let actual = iv.as_ref().map_or(false, |iv| in_interval(iv, &key));
                            // No range at all is a full-prefix scan (module docs): it has no
                            // predicate, so NULL keys are included. A range never matches NULL.
                            let expected = if lower.is_none() && upper.is_none() {
                                true
                            } else {
                                sql_matches(v, lower, upper)
                            };
                            assert_eq!(
                                actual, expected,
                                "desc={desc} nulls_first={nulls_first} lower={lower:?} upper={upper:?} v={v:?} rowid={rowid:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn ascending_range_contains_five_to_eight() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let iv = scan_interval(&env, false, false, Some((5, true)), Some((9, false)))?.expect("non-empty");
    assert!(in_interval(&iv, &hand_key(TEST_OID, &[(Some(5), false, false)], Some(1))));
    assert!(in_interval(&iv, &hand_key(TEST_OID, &[(Some(8), false, false)], Some(2))));
    assert!(!in_interval(&iv, &hand_key(TEST_OID, &[(Some(9), false, false)], Some(3))));
    assert!(!in_interval(&iv, &hand_key(TEST_OID, &[(None, false, false)], Some(4))));
    Ok(())
}

#[test]
fn empty_range_matches_nothing() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    assert!(scan_interval(&env, false, false, Some((9, false)), Some((5, true)))?.is_none());
    assert!(scan_interval(&env, true, true, Some((5, true)), Some((5, false)))?.is_none());
    Ok(())
}

#[test]
fn null_bound_matches_nothing_and_null_key_selects_null_entries() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let null = Datum::Null;
    let five = Datum::Int4(5);
    let cols = [KeyColumn::asc(TypeId::INT4)];
    assert!(interval_for_bounds(&env, TEST_OID, &cols, std::slice::from_ref(&null), None, None)?.is_some());
    assert!(interval_for_bounds(&env, TEST_OID, &cols, &[], Some((&null, true)), None)?.is_none());
    assert!(interval_for_bounds(&env, TEST_OID, &cols, &[], None, Some((&null, false)))?.is_none());
    assert!(interval_for_bounds(&env, TEST_OID, &cols, &[], Some((&five, true)), None)?.is_some());
    Ok(())
}

#[test]
fn equality_prefix_selects_one_leading_value() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let cols = [KeyColumn::desc(TypeId::INT4), KeyColumn::asc(TypeId::INT4)];
    let eq = [Datum::Int4(3)];
    let five = Datum::Int4(5);
    let iv = interval_for_bounds(&env, TEST_OID, &cols, &eq, Some((&five, true)), None)?;
    for a in [None, Some(2), Some(3), Some(4)] {
        for b in [None, Some(-1), Some(4), Some(5), Some(6)] {
            let key = hand_key(TEST_OID, &[(a, true, true), (b, false, false)], Some(77));
            let expected = a == Some(3) && b.map_or(false, |x| x >= 5);
            let actual = iv.as_ref().map_or(false, |iv| in_interval(iv, &key));
            assert_eq!(actual, expected, "a={a:?} b={b:?}");
        }
    }
    Ok(())
}

fn int4_index(unique: bool, nulls_not_distinct: bool) -> IndexDesc {
    IndexDesc {
        valid: true,
        stale: None,
        oid: 16401,
        name: "t_a_idx".to_string(),
        unique,
        primary: false,
        deferrable: false,
        nulls_not_distinct,
        keys: vec![IdxKeyDesc {
            column: Some(1),
            expr: None,
            ty: TypeId::INT4,
            descending: false,
            nulls_first: false,
            label: "a".to_string(),
        }],
        include: Vec::new(),
        key_cols: vec![KeyColumn::asc(TypeId::INT4)],
        predicate: None,
        constraint: None,
        method: pgarbor_catalog::model::IndexMethod::Btree,
        exclusion: Vec::new(),
        without_overlaps: false,
        checks: Vec::new(),
        rules: vec![pgarbor_catalog::index_am::KeyRule::Ordered],
        key_options: Vec::new(),
        returned: Vec::new(),
        support: vec![None],
        options: Vec::new(),
    }
}

#[test]
fn entry_keys_follow_unique_and_null_suffix_rules() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let cell = Cell::new(1);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);

    // Unique, no NULL: no suffix, the key is its own probe.
    let uniq = int4_index(true, false);
    let one = make_entry(&mut ex, &uniq, 7, &[Datum::Int4(1)])?.expect("entry");
    assert_eq!(one.key, hand_key(16401, &[(Some(1), false, false)], None));
    assert_eq!(one.probe, Some(one.key.clone()));
    assert_eq!(one.values, vec![Datum::Int4(1)]);

    // Unique with NULL (NULLS DISTINCT): rowid suffix, never a probe, distinct per row.
    let null1 = make_entry(&mut ex, &uniq, 8, &[Datum::Null])?.expect("entry");
    let null2 = make_entry(&mut ex, &uniq, 9, &[Datum::Null])?.expect("entry");
    assert_eq!(null1.key, hand_key(16401, &[(None, false, false)], Some(8)));
    assert_eq!(null1.probe, None);
    assert_ne!(null1.key, null2.key);

    // Unique with NULL under NULLS NOT DISTINCT: no suffix, probe present.
    let nnd = int4_index(true, true);
    let n = make_entry(&mut ex, &nnd, 10, &[Datum::Null])?.expect("entry");
    assert_eq!(n.key, hand_key(16401, &[(None, false, false)], None));
    assert_eq!(n.probe, Some(n.key.clone()));

    // Non-unique: always suffixed, never a probe.
    let plain = int4_index(false, false);
    let p = make_entry(&mut ex, &plain, 11, &[Datum::Int4(1)])?.expect("entry");
    assert_eq!(p.key, hand_key(16401, &[(Some(1), false, false)], Some(11)));
    assert_eq!(p.probe, None);
    Ok(())
}

#[test]
fn oversized_include_payload_is_54000() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let cell = Cell::new(1);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);

    // INCLUDE (b) text: its payload counts toward the index tuple size.
    let mut idx = int4_index(false, false);
    idx.include.push(IdxKeyDesc {
        column: Some(2),
        expr: None,
        ty: TypeId::TEXT,
        descending: false,
        nulls_first: false,
        label: "b".to_string(),
    });
    let small = make_entry(&mut ex, &idx, 1, &[Datum::Int4(1), Datum::Text("small".to_string())])?;
    assert!(small.is_some());
    let big = Datum::Text("x".repeat(12800));
    let row = [Datum::Int4(2), big];
    let entry = make_entry(&mut ex, &idx, 2, &row)?.expect("entry");
    // It compresses well, as in PostgreSQL.
    entry.check_size(&ex, &idx, 2, &row)?;
    let mut state = 1u32;
    let mut noise = || { state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); char::from(b' ' + (state >> 24) as u8 % 90) };
    let row = [Datum::Int4(3), Datum::Text((0..12800).map(|_| noise()).collect())];
    let entry = make_entry(&mut ex, &idx, 3, &row)?.expect("entry");
    let err = entry.check_size(&ex, &idx, 3, &row).expect_err("oversized tuple must fail");
    assert_eq!(err.sqlstate.code(), "54000");
    Ok(())
}

#[test]
fn an_entry_gives_back_the_columns_of_its_row() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let cell = Cell::new(1);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);

    // (a int4, b numeric, c int4) INCLUDE (d text) over a table (a, b, c, d, e).
    let mut idx = int4_index(false, false);
    let column = |attnum: i16, ty: TypeId| IdxKeyDesc {
        column: Some(attnum),
        expr: None,
        ty,
        descending: false,
        nulls_first: false,
        label: format!("c{attnum}"),
    };
    let numeric = TypeId::of(pgarbor_types::oids::NUMERIC);
    for (attnum, ty) in [(2, numeric), (3, TypeId::INT4)] {
        idx.keys.push(column(attnum, ty));
        idx.key_cols.push(KeyColumn::asc(ty));
    }
    idx.include.push(column(4, TypeId::TEXT));
    let amount = |digits: &str| pgarbor_types::numeric::io::parse_numeric(digits).map(Datum::Numeric);
    let row = [Datum::Int4(7), amount("1.50")?, Datum::Null, Datum::Text("x".into()), Datum::Int4(9)];
    let e = make_entry(&mut ex, &idx, 5, &row)?.expect("entry");
    assert_eq!(rowid_of_entry_value(&e.value)?, 5);
    let env = &ex.cx.se.env;
    let mut covered = row.to_vec();
    covered[4] = Datum::Null;
    assert_eq!(entry_row(env, &idx, &e.key, &e.value, 5)?, Some(covered));
    // An entry of an older file has no stored columns.
    assert_eq!(entry_row(env, &idx, &e.key, &entry_value(5), 5)?, None);

    // Equal keys, but the value keeps the digits apart.
    let mut other = row.clone();
    other[1] = amount("1.5")?;
    let o = make_entry(&mut ex, &idx, 5, &other)?.expect("entry");
    assert_eq!(o.key, e.key);
    assert_ne!(o.value, e.value);

    // Keys that lead back to their values need nothing stored.
    let plain = int4_index(false, false);
    let p = make_entry(&mut ex, &plain, 6, &row)?.expect("entry");
    assert_eq!(p.value, entry_value(6));
    let only_a = vec![Datum::Int4(7), Datum::Null, Datum::Null, Datum::Null, Datum::Null];
    assert_eq!(entry_row(&ex.cx.se.env, &plain, &p.key, &p.value, 5)?, Some(only_a));
    Ok(())
}

#[test]
fn entry_value_roundtrips_rowid() -> Result<()> {
    // The top bit is the mark of a built entry, so rowids stay below it.
    for n in [0u64, 1, 255, 1 << 40, u64::MAX >> 1] {
        assert_eq!(rowid_of_entry_value(&entry_value(n))?, n);
        let mut built = entry_value(n);
        mark_built(&mut built);
        assert_eq!(rowid_of_entry_value(&built)?, n);
    }
    assert!(rowid_of_entry_value(&[1, 2, 3]).is_err());
    Ok(())
}
