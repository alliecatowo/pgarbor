use super::*;
use crate::plan::{Estimate, NodeKind, OutCol, PlanNode, SeqScan, TableRef};
use pgarbor_sql::ir::{ArrayExpr, OpExpr, OpRef, RowCompare, RowCompareKind, ScalarArrayOp, SubPlanRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeId};

fn dummy_subplan(kind: SubLinkKind, startup: f64, total: f64, rows: f64, is_initplan: bool, use_hash: bool) -> (SubPlanDef, BoundExpr) {
    let node = PlanNode {
        kind: NodeKind::SeqScan(SeqScan {
            table: TableRef {
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
                oid: 16384,
                schema: "public".into(),
                name: "t".into(),
                alias: "t".into(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
            },
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![true],
            sample: None,
            tid: None,
        }),
        out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        est: Estimate { startup_cost: startup, total_cost: total, rows, width: 4 },
        props: Vec::new(), hints: Default::default(),
        vars: Vec::new(),
        ordering: Vec::new(),
        level: 0,
    };
    let def = SubPlanDef {
        id: 0,
        plan_num: 0,
        kind,
        plan: node,
        n_params: 0,
        is_initplan,
        volatility: Volatility::Immutable,
    };
    let expr = BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind,
            test: None,
            ops: if use_hash {
                vec![OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 }]
            } else {
                Vec::new()
            },
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash,
            unknown_eq_false: false,
        })),
        TypeId::BOOL,
    );
    (def, expr)
}

#[test]
fn subplan_eval_cost_matches_pg_exists_and_skips_initplan() {
    let (def, expr) = dummy_subplan(SubLinkKind::Exists, 0.0, 2.25, 2.0, false, false);
    let cost = subplan_eval_cost(&[def], [&expr]);
    assert!((cost - 1.125).abs() < 1e-12, "got {cost}");

    let (init_def, init_expr) = dummy_subplan(SubLinkKind::Exists, 0.0, 2.25, 2.0, true, false);
    assert_eq!(subplan_eval_cost(&[init_def], [&init_expr]), 0.0);

    let (any_def, any_expr) = dummy_subplan(SubLinkKind::Any, 0.0, 10.0, 100.0, false, false);
    let any_cost = subplan_eval_cost(&[any_def], [&any_expr]);
    assert!((any_cost - (5.0 + 50.0 * cpu_operator_cost())).abs() < 1e-12, "got {any_cost}");

    let (hash_def, hash_expr) = dummy_subplan(SubLinkKind::Any, 0.0, 10.0, 100.0, false, true);
    assert!((subplan_eval_cost(&[hash_def], [&hash_expr]) - cpu_operator_cost()).abs() < 1e-12);
}

#[test]
fn boundary_stops_after_row_compare_and_handles_non_eq_saop() -> pgarbor_common::Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let idx = pgarbor_catalog::model::Index {
        oid: 20001,
        name: "idx_ab".into(),
        namespace: 2200,
        table: 20000,
        owner: 10,
        method: IndexMethod::Btree,
        user_am: 0,
        keys: vec![
            pgarbor_catalog::model::IndexKey {
                column: Some(1),
                expr: None,
                name: "a".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                entry_collation: 0,
                opclass: 1978,
                opclass_options: Vec::new(),
                descending: false,
                nulls_first: false,
                stat_target: None,
            },
            pgarbor_catalog::model::IndexKey {
                column: Some(2),
                expr: None,
                name: "b".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                entry_collation: 0,
                opclass: 1978,
                opclass_options: Vec::new(),
                descending: false,
                nulls_first: false,
                stat_target: None,
            },
        ],
        n_key_columns: 2,
        unique: false,
        nulls_not_distinct: false,
        primary: false,
        exclusion: false,
        immediate: true,
        clustered: false,
        valid: true,
        state: pgarbor_catalog::model::IndexState::Ready,
        replident: false,
        predicate: None,
        constraint: None,
        options: Vec::new(),
        persistence: pgarbor_catalog::model::relation::Persistence::Permanent,
        parent: 0,
        tablespace: 0,
        filenode: 0,
        citext_by_ctype: false,
        checked_with: 0,
        keys_by_opclass: true,
    };
    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = crate::context::PlannerState::new(&ctx);
    let rel = RelEstimate::of_catalog(
        &st,
        20000,
        Box::leak(Box::new({
            let mut s = pgarbor_catalog::model::stats::RelationStats::new(20000);
            s.pages = 10;
            s.tuples = 1000.0;
            s.columns = vec![pgarbor_catalog::model::stats::ColumnStats {
                attnum: 1,
                inherited: false,
                null_frac: 0.0,
                width: 4,
                distinct: 5.0,
                slots: Vec::new(),
            }];
            s
        })),
        0.0,
    );
    let lt_op = OpRef { op: 97, proc: 66, name: "<".into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    let eq_op = OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    let c1 = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let c2 = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let v1 = BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4);
    let rc = BoundExpr::new(
        ExprKind::RowCompare(Box::new(RowCompare {
            kind: RowCompareKind::Lt,
            left: vec![c1.clone()],
            right: vec![v1.clone()],
            ops: vec![lt_op.clone()],
            eq_ops: vec![eq_op.clone()],
        })),
        TypeId::BOOL,
    );
    let eq2 = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: eq_op, args: vec![c2.clone(), v1.clone()] })), TypeId::BOOL);
    let mut m = IndexMatch::whole(&idx, &[]);
    m.conds = vec![rc, eq2.clone()];
    m.columns = vec![0, 1];
    assert_eq!(boundary(&rel, &idx, &[], &m, 100.0), (1, 1.0));

    // Non-equality SAOP (`< ANY`) multiplies searches by array length but does not mark column equal.
    let arr = BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements: vec![v1.clone(), v1.clone()], elem_type: oids::INT4, multidims: false })),
        TypeId::INT4_ARRAY,
    );
    let lt_any = BoundExpr::new(
        ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op: lt_op, use_or: true, left: c1, right: arr })),
        TypeId::BOOL,
    );
    m.conds = vec![lt_any, eq2];
    m.columns = vec![0, 1];
    // Since `< ANY` is not equality, col 0 is skipped using `values * sel(skipped)`:
    // without a histogram each `<` has sel 0.5, so `< ANY (2 elems)` has sel 1 - 0.5^2 = 0.75;
    // (5 * 0.75).round_ties_even() = 4.0, times 2 array elements = 8.0 (vs 2.0 if treated as `=`).
    assert_eq!(boundary(&rel, &idx, &[], &m, 100.0), (2, 8.0));
    Ok(())
}

#[test]
fn cost_params_override_and_restore_all_six_gucs() {
    let base_default = crate::cost::cost_node("seqscan", 1000.0, 8192, &[]).unwrap();
    let idx_default = crate::cost::cost_node("indexscan", 10.0, 8, &[]).unwrap();
    let op_default = crate::cost::cost_node("filter", 100.0, 8, &[crate::plan::Estimate { rows: 100.0, ..Default::default() }]).unwrap();
    let f_default = fetched(500.0, 1000.0);

    {
        let _g = crate::context::install_cost_params(crate::context::CostParams {
            seq_page_cost: 3.0,
            random_page_cost: 10.0,
            effective_cache_size: 16.0,
            cpu_tuple_cost: 0.05,
            cpu_index_tuple_cost: 0.02,
            cpu_operator_cost: 0.01,
        });
        let base = crate::cost::cost_node("seqscan", 1000.0, 8192, &[]).unwrap();
        assert!((base.total_cost - (1000.0 * 3.0 + 1000.0 * 0.05)).abs() < 1e-9);
        assert!(base.total_cost > base_default.total_cost);
        let idx = crate::cost::cost_node("indexscan", 10.0, 8, &[]).unwrap();
        assert!((idx.startup_cost - 10.0).abs() < 1e-9);
        assert!((idx.total_cost - (10.0 + 10.0 * (0.02 + 0.05 + 10.0))).abs() < 1e-9);
        assert!(idx.total_cost > idx_default.total_cost);
        let flt = crate::cost::cost_node("filter", 100.0, 8, &[crate::plan::Estimate { rows: 100.0, ..Default::default() }]).unwrap();
        assert!((flt.total_cost - 1.0).abs() < 1e-9);
        assert!(flt.total_cost > op_default.total_cost);
        assert!(fetched(500.0, 1000.0) > f_default);
    }

    // Guard drop restores exact defaults.
    assert_eq!(crate::cost::cost_node("seqscan", 1000.0, 8192, &[]).unwrap().total_cost, base_default.total_cost);
    assert_eq!(crate::cost::cost_node("indexscan", 10.0, 8, &[]).unwrap().total_cost, idx_default.total_cost);
    assert_eq!(fetched(500.0, 1000.0), f_default);
}
