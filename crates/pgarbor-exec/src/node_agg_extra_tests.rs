use super::*;
use super::super::fast::FastBinOp;
use super::super::hash::murmurhash32;

#[test]
fn input_presorted_by_matches_plain_sort_prefix_only() {
    use pgarbor_plan::plan::{OutCol, SortNode, ValuesScan};
    let sort_child = |keys: Vec<SortKeySpec>| {
        let vscan = PlanNode::new(
            NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)),
            vec![OutCol { name: "a".into(), ty: int4() }],
        );
        PlanNode::new(
            NodeKind::Sort(Box::new(SortNode { input: vscan, keys, limit: None, presorted: 0 })),
            vec![OutCol { name: "a".into(), ty: int4() }],
        )
    };
    let asc_spec = SortKeySpec { expr: BoundExpr::input_ref(0, int4()), descending: false, nulls_first: false, collation: 0, using_op: None };
    let desc_spec = SortKeySpec { descending: true, nulls_first: true, ..asc_spec.clone() };
    let rt_asc = vec![SortKeyRt::from_spec(&asc_spec)];

    let make_node = |strategy: AggStrategy, input: PlanNode, group_keys: Vec<BoundExpr>| AggregateNode {
        strategy,
        input,
        group_keys,
        aggs: Vec::new(),
        grouping_sets: None,
        expected_groups: vec![1.0],
        having: None,
        split: AggSplit::Simple,
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
    };

    assert!(input_presorted_by(&make_node(AggStrategy::Plain, sort_child(vec![asc_spec.clone()]), Vec::new()), &rt_asc));
    assert!(!input_presorted_by(&make_node(AggStrategy::Plain, sort_child(vec![desc_spec]), Vec::new()), &rt_asc));
    assert!(!input_presorted_by(&make_node(AggStrategy::Hashed, sort_child(vec![asc_spec.clone()]), Vec::new()), &rt_asc));
    assert!(input_presorted_by(
        &make_node(
            AggStrategy::Sorted,
            sort_child(vec![SortKeySpec { expr: BoundExpr::input_ref(1, int4()), ..asc_spec.clone() }, asc_spec]),
            vec![BoundExpr::input_ref(1, int4())],
        ),
        &rt_asc
    ));
}

#[test]
fn simplehash_order_matches_pg187_hash_array_union_vectors() {
    // PG 18.7 hash_array() values for array[1,2..9].
    let hashes: [u32; 8] = [
        2_207_167_025, // {1,2}
        1_044_587_730, // {1,3}
        61_604_966,    // {1,4}
        4_037_384_887, // {1,5}
        1_638_713_387, // {1,6}
        93_888_826,    // {1,7}
        3_320_049_471, // {1,8}
        2_745_060_633, // {1,9}
    ];
    let run = |count: usize, est_rows: f64| -> Vec<usize> {
        let nbuckets = hash_choose_num_buckets(DEFAULT_HASH_ENTRY_SIZE, est_rows, 4 << 20);
        let mut order = SimpleHashOrder::new(nbuckets);
        for (gi, &h) in hashes.iter().take(count).enumerate() {
            order.insert(murmurhash32(h), gi);
        }
        order.emit_order()
    };
    // union.out:550 — 4 estimated input rows, 3 distinct arrays ({1,4}, {1,2}, {1,3})
    assert_eq!(run(3, 4.0), vec![2, 0, 1]);
    // 5 estimated rows -> size=8: {1,2}, {1,4}, {1,3}
    assert_eq!(run(3, 5.0), vec![0, 2, 1]);
    // 4 distinct, 5 estimated -> {1,2}, {1,4}, {1,5}, {1,3}
    assert_eq!(run(4, 5.0), vec![0, 2, 3, 1]);
    // 5 distinct, 6 estimated -> {1,2}, {1,6}, {1,4}, {1,5}, {1,3}
    assert_eq!(run(5, 6.0), vec![0, 4, 2, 3, 1]);
    // 8 distinct, 8 estimated -> grows 8->16 on the 8th insert: {1,9},{1,2},{1,6},{1,8},{1,4},{1,5},{1,3},{1,7}
    assert_eq!(run(8, 8.0), vec![7, 0, 4, 6, 2, 3, 1, 5]);
}

#[test]
fn simplehash_order_clear_resets_to_initial_capacity() {
    let mut order = SimpleHashOrder::new(4);
    assert_eq!(order.slots.len(), 4);
    for gi in 0..8 {
        order.insert(murmurhash32(gi as u32), gi);
    }
    assert!(order.slots.len() > 4);
    order.clear();
    assert_eq!(order.members, 0);
    assert_eq!(order.slots.len(), 4);
    assert!(order.emit_order().is_empty());
}

#[test]
fn nondeterministic_collation_groups_merge_and_keep_first_representative() -> Result<()> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let def = |name: &str, val: &str| DefItem {
        name: name.to_string(),
        value: Some(DefVal::Str(val.to_string())),
        pos: None,
        arg_pos: None,
    };
    let mut coll_oid = 0;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        coll_oid = t
            .create_collation(
                false,
                &QName::new(None, "ci"),
                None,
                &[def("provider", "icu"), def("locale", "und-u-ks-level2"), def("deterministic", "false")],
            )?
            .expect("ci collation");
        Ok(())
    })?;
    let key_expr = BoundExpr { collation: coll_oid, ..BoundExpr::input_ref(0, text()) };
    for (input, want_rep, sorted) in [
        (
            vec![
                vec![Datum::Text("b".into()), Datum::Int4(1)],
                vec![Datum::Text("B".into()), Datum::Int4(2)],
                vec![Datum::Text("".into()), Datum::Int4(3)],
            ],
            "b",
            false,
        ),
        (
            vec![
                vec![Datum::Text("B".into()), Datum::Int4(2)],
                vec![Datum::Text("b".into()), Datum::Int4(1)],
                vec![Datum::Text("".into()), Datum::Int4(3)],
            ],
            "B",
            false,
        ),
        (
            vec![
                vec![Datum::Text("B".into()), Datum::Int4(2)],
                vec![Datum::Text("b".into()), Datum::Int4(1)],
                vec![Datum::Text("".into()), Datum::Int4(3)],
            ],
            "B",
            true,
        ),
    ] {
        let mut op = operator(input, vec![key_expr.clone()], vec![count_star(), sum_int4(1)], None, sorted)?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(12345u128);
        let se = SessionEnv::new(env.clone(), pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        let rows = drain(&mut op, &mut ex)?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec![Datum::Text(want_rep.into()), Datum::Int8(2), Datum::Int8(3)]);
        assert_eq!(rows[1], vec![Datum::Text("".into()), Datum::Int8(1), Datum::Int8(3)]);
    }
    Ok(())
}

#[test]
fn fast_agg_int_overflow_and_float_edge_cases() {
    // sum(int4) -> int8 overflow raises 22003 "bigint out of range" if final sum exceeds i64.
    let mut s4 = FastAgg::SumInt4 { sum: i128::from(i64::MAX) + 1, has: true };
    let err = s4.finalize().unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "bigint out of range");
    s4 = FastAgg::SumInt4 { sum: i128::from(i32::MAX) * 3, has: true };
    assert_eq!(s4.finalize().unwrap(), Datum::Int8(6_442_450_941));

    // sum(int8) -> numeric handles i128 overflow seamlessly.
    let spec8 = FastAggSpec::SumInt8 { arg: FastArg::Col(0) };
    let mut s8 = FastAgg::SumInt8 { sum: i128::MAX - 2, has: true, overflow: None };
    spec8.step(&mut s8, &[Datum::Int8(10)]).unwrap();
    assert!(matches!(s8, FastAgg::SumInt8 { overflow: Some(_), .. }));
    let want = arith::add(&Numeric::from_i128(i128::MAX - 2), &Numeric::from_i64(10)).unwrap();
    assert_eq!(s8.finalize().unwrap(), Datum::Numeric(want));

    // avg(int8) -> numeric handles i128 overflow seamlessly.
    let spec_a8 = FastAggSpec::AvgInt8 { arg: FastArg::Col(0) };
    let mut a8 = FastAgg::AvgInt { sum: i128::MAX, n: 1, overflow: None };
    spec_a8.step(&mut a8, &[Datum::Int8(1)]).unwrap();
    let want_avg = arith::div(
        &arith::add(&Numeric::from_i128(i128::MAX), &Numeric::from_i64(1)).unwrap(),
        &Numeric::from_i64(2),
    )
    .unwrap();
    assert_eq!(a8.finalize().unwrap(), Datum::Numeric(want_avg));

    // min/max(float8): NaN > +Inf, NaN ties replace, -0.0 / +0.0 ties replace.
    let min_f8 = FastAggSpec::MinFloat8 { arg: FastArg::Col(0) };
    let max_f8 = FastAggSpec::MaxFloat8 { arg: FastArg::Col(0) };
    let f8 = |d: Datum| match d {
        Datum::Float8(v) => v,
        other => panic!("expected Float8, got {other:?}"),
    };
    let mut mn = min_f8.init();
    min_f8.step(&mut mn, &[Datum::Float8(f64::NAN)]).unwrap();
    min_f8.step(&mut mn, &[Datum::Float8(f64::INFINITY)]).unwrap();
    assert_eq!(mn.finalize().unwrap(), Datum::Float8(f64::INFINITY));
    min_f8.step(&mut mn, &[Datum::Float8(-0.0)]).unwrap();
    min_f8.step(&mut mn, &[Datum::Float8(0.0)]).unwrap();
    assert_eq!(f8(mn.finalize().unwrap()).to_bits(), 0.0f64.to_bits());
    min_f8.step(&mut mn, &[Datum::Float8(-0.0)]).unwrap();
    assert_eq!(f8(mn.finalize().unwrap()).to_bits(), (-0.0f64).to_bits());

    let mut mx = max_f8.init();
    max_f8.step(&mut mx, &[Datum::Float8(f64::INFINITY)]).unwrap();
    max_f8.step(&mut mx, &[Datum::Float8(f64::NAN)]).unwrap();
    assert!(f8(mx.finalize().unwrap()).is_nan());
    max_f8.step(&mut mx, &[Datum::Float8(1.0)]).unwrap();
    assert!(f8(mx.finalize().unwrap()).is_nan());
}

#[test]
fn fast_agg_binary_expr_arithmetic_null_and_overflow() {
    // int4: sum/avg/min/max/count over (col0 + col1), (col0 - col1), (col0 * col1).
    let add_i4 = FastArg::Int4Op { op: FastBinOp::Add, lhs: 0, rhs: 1 };
    let sub_i4 = FastArg::Int4Op { op: FastBinOp::Sub, lhs: 0, rhs: 1 };
    let mul_i4 = FastArg::Int4Op { op: FastBinOp::Mul, lhs: 0, rhs: 1 };

    let spec_sum = FastAggSpec::SumInt4 { arg: add_i4 };
    let spec_cnt = FastAggSpec::CountCol { arg: add_i4 };
    let spec_min = FastAggSpec::MinInt4 { arg: sub_i4 };
    let spec_max = FastAggSpec::MaxInt4 { arg: mul_i4 };
    let spec_avg = FastAggSpec::AvgInt4 { arg: add_i4 };

    let mut a_sum = spec_sum.init();
    let mut a_cnt = spec_cnt.init();
    let mut a_min = spec_min.init();
    let mut a_max = spec_max.init();
    let mut a_avg = spec_avg.init();

    // NULL propagation must NOT raise overflow even when the non-null operand is i32::MAX.
    for row in [
        [Datum::Null, Datum::Int4(i32::MAX)],
        [Datum::Int4(i32::MAX), Datum::Null],
        [Datum::Null, Datum::Null],
    ] {
        spec_sum.step(&mut a_sum, &row).unwrap();
        spec_cnt.step(&mut a_cnt, &row).unwrap();
        spec_min.step(&mut a_min, &row).unwrap();
        spec_max.step(&mut a_max, &row).unwrap();
        spec_avg.step(&mut a_avg, &row).unwrap();
    }
    assert_eq!(a_sum.finalize().unwrap(), Datum::Null);
    assert_eq!(a_cnt.finalize().unwrap(), Datum::Int8(0));
    assert_eq!(a_min.finalize().unwrap(), Datum::Null);
    assert_eq!(a_max.finalize().unwrap(), Datum::Null);
    assert_eq!(a_avg.finalize().unwrap(), Datum::Null);

    for row in [
        [Datum::Int4(10), Datum::Int4(3)],
        [Datum::Int4(-4), Datum::Int4(6)],
        [Datum::Int4(7), Datum::Null],
    ] {
        spec_sum.step(&mut a_sum, &row).unwrap();
        spec_cnt.step(&mut a_cnt, &row).unwrap();
        spec_min.step(&mut a_min, &row).unwrap();
        spec_max.step(&mut a_max, &row).unwrap();
        spec_avg.step(&mut a_avg, &row).unwrap();
    }
    assert_eq!(a_sum.finalize().unwrap(), Datum::Int8(15));
    assert_eq!(a_cnt.finalize().unwrap(), Datum::Int8(2));
    assert_eq!(a_min.finalize().unwrap(), Datum::Int4(-10));
    assert_eq!(a_max.finalize().unwrap(), Datum::Int4(30));
    assert_eq!(
        a_avg.finalize().unwrap(),
        Datum::Numeric(arith::div(&Numeric::from_i128(15), &Numeric::from_i64(2)).unwrap())
    );

    // int4 overflow raises 22003 "integer out of range" (including count(a + b)).
    for (arg, row) in [
        (add_i4, [Datum::Int4(i32::MAX), Datum::Int4(1)]),
        (sub_i4, [Datum::Int4(i32::MIN), Datum::Int4(1)]),
        (mul_i4, [Datum::Int4(i32::MAX), Datum::Int4(2)]),
    ] {
        let s = FastAggSpec::SumInt4 { arg };
        let err = s.step(&mut s.init(), &row).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22003");
        assert_eq!(err.message, "integer out of range");

        let c = FastAggSpec::CountCol { arg };
        let err = c.step(&mut c.init(), &row).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22003");
        assert_eq!(err.message, "integer out of range");
    }

    // int8 overflow raises 22003 "bigint out of range", NULL skips overflow.
    let add_i8 = FastArg::Int8Op { op: FastBinOp::Add, lhs: 0, rhs: 1 };
    let sub_i8 = FastArg::Int8Op { op: FastBinOp::Sub, lhs: 0, rhs: 1 };
    let mul_i8 = FastArg::Int8Op { op: FastBinOp::Mul, lhs: 0, rhs: 1 };
    let s8 = FastAggSpec::SumInt8 { arg: add_i8 };
    let mut a8 = s8.init();
    s8.step(&mut a8, &[Datum::Int8(i64::MAX), Datum::Null]).unwrap();
    assert_eq!(a8.finalize().unwrap(), Datum::Null);
    for (arg, row) in [
        (add_i8, [Datum::Int8(i64::MAX), Datum::Int8(1)]),
        (sub_i8, [Datum::Int8(i64::MIN), Datum::Int8(1)]),
        (mul_i8, [Datum::Int8(i64::MAX), Datum::Int8(2)]),
    ] {
        let spec = FastAggSpec::SumInt8 { arg };
        let err = spec.step(&mut spec.init(), &row).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22003");
        assert_eq!(err.message, "bigint out of range");
    }

    // float8 overflow and mul underflow raise exact PG 18.7 22003 messages; NULL skips errors.
    let add_f8 = FastArg::Float8Op { op: FastBinOp::Add, lhs: 0, rhs: 1 };
    let mul_f8 = FastArg::Float8Op { op: FastBinOp::Mul, lhs: 0, rhs: 1 };
    let sf8 = FastAggSpec::SumFloat8 { arg: add_f8 };
    let mut af8 = sf8.init();
    sf8.step(&mut af8, &[Datum::Float8(f64::MAX), Datum::Null]).unwrap();
    assert_eq!(af8.finalize().unwrap(), Datum::Null);
    let err = sf8.step(&mut af8, &[Datum::Float8(f64::MAX), Datum::Float8(f64::MAX)]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "value out of range: overflow");

    let mf8 = FastAggSpec::SumFloat8 { arg: mul_f8 };
    let err = mf8.step(&mut mf8.init(), &[Datum::Float8(1e-200), Datum::Float8(1e-200)]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "value out of range: underflow");
    // Inf + Inf is Inf (not overflow).
    sf8.step(&mut af8, &[Datum::Float8(f64::INFINITY), Datum::Float8(f64::INFINITY)]).unwrap();
    assert_eq!(af8.finalize().unwrap(), Datum::Float8(f64::INFINITY));
}
