use super::*;
use pgarbor_sql::ir::OpRef;
use pgarbor_types::TypeId;
use pgarbor_types::catalog_data::Volatility;

fn col(attnum: i16) -> BoundExpr {
    BoundExpr::column(0, 1, attnum, TypeId::of(23))
}

fn key(e: BoundExpr, descending: bool) -> SortKeySpec {
    SortKeySpec { expr: e, descending, nulls_first: descending, collation: 0, using_op: None }
}

#[test]
fn ordering_prefix_satisfied() {
    let have = vec![key(col(1), false), key(col(2), false)];
    assert!(ordering_satisfies(&have, &[key(col(1), false)]).unwrap());
    assert!(ordering_satisfies(&have, &have).unwrap());
    assert!(ordering_satisfies(&have, &[]).unwrap());
}

#[test]
fn ordering_mismatch_not_satisfied() {
    let have = vec![key(col(1), false)];
    // wrong column
    assert!(!ordering_satisfies(&have, &[key(col(2), false)]).unwrap());
    // wrong direction
    assert!(!ordering_satisfies(&have, &[key(col(1), true)]).unwrap());
    // longer than the child ordering
    assert!(!ordering_satisfies(&have, &[key(col(1), false), key(col(2), false)]).unwrap());
    // not a prefix
    let have2 = vec![key(col(1), false), key(col(2), false)];
    assert!(!ordering_satisfies(&have2, &[key(col(2), false)]).unwrap());
}

#[test]
fn ordering_using_op_must_match() {
    let op = OpRef {
        op: 97,
        proc: 65,
        name: "<".to_string(),
        volatility: Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    let have = vec![key(col(1), false)];
    let mut want = key(col(1), false);
    want.using_op = Some(op);
    assert!(!ordering_satisfies(&have, &[want]).unwrap());
}

#[test]
fn sort_key_specs_maps_target_entries() {
    let vars = vec![col(1), col(2)];
    let keys = vec![SortKey { target_idx: 1, descending: true, nulls_first: true, using_op: None }];
    let specs = sort_key_specs(&keys, &vars).unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].expr, col(2));
    assert!(specs[0].descending && specs[0].nulls_first);
    assert_eq!(specs[0].collation, 0);
    // missing target entry is an internal error, never a panic
    let bad = vec![SortKey { target_idx: 5, descending: false, nulls_first: false, using_op: None }];
    assert!(sort_key_specs(&bad, &vars).is_err());
}

/// PostgreSQL's `preprocess_limit`: the number of rows wins over a part of them.
#[test]
fn a_limit_says_which_part_of_the_input_is_read() {
    let known = |n: f64| Some(RowCount::Known(n));
    let share = |limit, offset| Share { limit, offset };
    assert_eq!(part_below(&share(known(10.0), known(5.0)), 0.0), 15.0);
    assert_eq!(part_below(&share(known(10.0), known(5.0)), 3.0), 3.0);
    assert_eq!(part_below(&share(known(10.0), None), 0.5), 10.0);
    assert_eq!(part_below(&share(Some(RowCount::Unknown), None), 0.0), 0.1);
    assert_eq!(part_below(&share(Some(RowCount::Unknown), None), 3.0), 3.0);
    assert_eq!(part_below(&share(None, known(5.0)), 0.0), 0.0);
    assert_eq!(part_below(&share(None, known(5.0)), 1.0), 6.0);
    assert_eq!(part_below(&share(None, Some(RowCount::Unknown)), 0.95), 0.0);
}

#[test]
fn postpone_targets_defers_nonkey_sublink_alongside_srf() {
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{FuncCallExpr, SubLink, SubLinkKind};
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalScan, ScanSource};
    use crate::plan::OutCol;

    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let srf = BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: 1067,
            name: "generate_series".into(),
            args: vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4), two.clone()],
            variadic: false,
            retset: true,
            volatility: Volatility::Immutable,
            strict: true,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::INT4,
    );
    let sub_q = BoundQuery {
        body: pgarbor_sql::ir::QueryBody::Select(Box::new(BoundSelect {
            range_table: Vec::new(),
            from: Vec::new(),
            where_: None,
            target_list: vec![pgarbor_sql::ir::TargetEntry {
                expr: BoundExpr::column(1, 1, 1, TypeId::INT4),
                name: "two".into(),
                junk: false,
                origin: None,
            }],
            group_by: pgarbor_sql::ir::GroupBy::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: false,
        })),
        ctes: Vec::new(),
        output: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let arr_sub = BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Array,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(sub_q.clone()),
        })),
        TypeId::of(oids::INT4_ARRAY),
    );
    let scan = LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::Values { rows: Vec::new() },
            quals: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            policies: Vec::new(),
            reads: None,
        })),
        vars: vec![two.clone(), tenthous.clone()],
        out: vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
        rels: vec![1],
        level: 0,
    };
    let proj = LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject {
            input: scan,
            exprs: vec![srf, arr_sub.clone(), tenthous.clone()],
            n_visible: 2,
            has_srf: true,
        })),
        vars: Vec::new(),
        out: vec![
            OutCol { name: "generate_series".into(), ty: TypeId::INT4 },
            OutCol { name: "array".into(), ty: TypeId::of(oids::INT4_ARRAY) },
            OutCol { name: "tenthous".into(), ty: TypeId::INT4 },
        ],
        rels: vec![1],
        level: 0,
    };
    let sel = BoundSelect {
        range_table: Vec::new(),
        from: Vec::new(),
        where_: None,
        target_list: Vec::new(),
        group_by: pgarbor_sql::ir::GroupBy::default(),
        having: None,
        distinct: DistinctSpec::None,
        windows: Vec::new(),
        has_aggs: false,
        has_windows: false,
        has_target_srfs: true,
        has_sublinks: true,
    };
    let q = BoundQuery {
        order_by: vec![SortKey { target_idx: 2, descending: false, nulls_first: false, using_op: None }],
        ..sub_q
    };
    let (lower, postponed) = postpone_targets(&st, proj, &sel, &q);
    assert!(postponed.is_some());
    assert!(!lower.vars.iter().any(|e| e.contains_sublink()), "expected SubLink postponed out of lower: {:?}", lower.vars);
    assert!(lower.vars.contains(&two), "expected outer column `two` pulled into lower: {:?}", lower.vars);
    assert!(lower.vars.contains(&tenthous), "expected sort key `tenthous` in lower: {:?}", lower.vars);
}
