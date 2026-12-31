use pgarbor_catalog::testing;
use pgarbor_sql::ir::{GroupBy, TargetEntry};
use pgarbor_types::TypeId;

use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalScan, ScanSource};
use crate::plan::{NodeKind, TableRef};

fn required_keys_of(partition_by: &[BoundExpr], order_by: &[SortKeySpec]) -> Vec<SortKeySpec> {
    required_keys(partition_by, order_by, &Equal::of(&[])).0
}

fn col(attnum: i16) -> BoundExpr {
    BoundExpr::column(0, 1, attnum, TypeId::INT4)
}

fn sort_key(expr: BoundExpr) -> SortExpr {
    SortExpr { expr, descending: false, nulls_first: false, using_op: None }
}

fn key(expr: BoundExpr) -> SortKeySpec {
    sort_expr_key(&sort_key(expr))
}

/// `row_number() OVER <window>` with the given window index.
fn row_number(window: usize) -> BoundExpr {
    let wf = WindowFunc {
        func: 3100,
        name: "row_number".to_string(),
        args: Vec::new(),
        is_agg: false,
        star: false,
        distinct: false,
        variadic: false,
        filter: None,
        ignore_nulls: false,
        window,
    };
    BoundExpr::new(ExprKind::WindowFunc(Box::new(wf)), TypeId::INT8)
}

fn window_def(partition: Vec<BoundExpr>, order: Vec<BoundExpr>) -> WindowDef {
    WindowDef {
        name: None,
        partition_by: partition,
        order_by: order.into_iter().map(sort_key).collect(),
        units: FrameUnits::Range,
        start: FrameBound::UnboundedPreceding,
        end: FrameBound::CurrentRow,
        exclusion: FrameExclusion::NoOthers,
        frame_is_default: true,
        between: false,
        copies: None,
        copied_order: false,
    }
}

/// Select block with two plain columns followed by one target entry per window call.
fn select(windows: Vec<WindowDef>, calls: Vec<BoundExpr>) -> BoundSelect {
    let mut target_list: Vec<TargetEntry> = [1i16, 2]
        .iter()
        .map(|&i| TargetEntry { expr: col(i), name: format!("c{i}"), junk: false, origin: None })
        .collect();
    for (i, e) in calls.into_iter().enumerate() {
        target_list.push(TargetEntry { expr: e, name: format!("rn{i}"), junk: false, origin: None });
    }
    BoundSelect {
        range_table: Vec::new(),
        from: Vec::new(),
        where_: None,
        target_list,
        group_by: GroupBy::default(),
        having: None,
        distinct: DistinctSpec::None,
        windows,
        has_aggs: false,
        has_windows: true,
        has_target_srfs: false,
        has_sublinks: false,
    }
}

/// Plain table scan with `ncols` int4 columns (range table entry 1).
fn scan(ncols: usize) -> LogicalPlan {
    scan_of(16384, ncols)
}

fn scan_of(oid: pgarbor_common::Oid, ncols: usize) -> LogicalPlan {
    let table = TableRef {
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
        oid,
        schema: "public".to_string(),
        name: "t".to_string(),
        alias: "t".to_string(),
        ncols: ncols as u32,
        col_types: vec![TypeId::INT4; ncols],
    };
    let vars: Vec<BoundExpr> = (1..=ncols).map(|i| col(i as i16)).collect();
    let out: Vec<OutCol> = (1..=ncols).map(|i| OutCol { name: format!("c{i}"), ty: TypeId::INT4 }).collect();
    let scan = LogicalScan {
        rt_index: 1,
        source: ScanSource::Table { table, is_virtual: false },
        quals: Vec::new(),
        with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
    };
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(scan)),
        vars,
        out,
        rels: vec![1],
        level: 0,
    }
}

#[test]
fn required_keys_partition_then_order() {
    let keys = required_keys_of(&[col(2)], &[key(col(1))]);
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0].expr, col(2));
    assert!(!keys[0].descending && !keys[0].nulls_first);
    assert_eq!(keys[1].expr, col(1));
}

#[test]
fn required_keys_drops_plain_order_key_repeating_partition() {
    let keys = required_keys_of(&[col(1)], &[key(col(1))]);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].expr, col(1));
}

#[test]
fn required_keys_sorts_a_repeated_key_as_order_by_does() {
    let desc = SortExpr { expr: col(1), descending: true, nulls_first: false, using_op: None };
    // One key, sorted as `ORDER BY` says: PostgreSQL shows `Sort Key: n DESC`.
    let keys = required_keys_of(&[col(1)], &[sort_expr_key(&desc)]);
    assert_eq!(keys.len(), 1);
    assert!(keys[0].descending);
}

#[test]
fn build_single_window_over_partition_and_order() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let sel = select(vec![window_def(vec![col(2)], vec![col(1)])], vec![row_number(0)]);

    let lp = build_windows(&mut st, scan(2), &sel, &[])?;
    let LogicalNode::Window(w) = &lp.node else {
        return Err(PgError::internal("expected a window node"));
    };
    assert_eq!(w.funcs.len(), 1);
    assert_eq!(w.funcs[0], row_number(0));
    assert_eq!(w.name, "w1");
    assert_eq!(w.partition_by, vec![col(2)]);
    assert_eq!(w.order_by.len(), 1);
    // The frame makes no difference to row_number(), so it gets the cheapest one.
    assert_eq!((w.units, w.frame_is_default, w.between), (FrameUnits::Rows, false, false));
    assert_eq!(lp.width(), 3);
    assert_eq!(lp.out[2].name, "row_number");
    assert_eq!(lp.vars[2], row_number(0));
    assert!(matches!(w.input.node, LogicalNode::Scan(_)));
    Ok(())
}

#[test]
fn identical_window_definitions_share_one_window() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let sel = select(
        vec![window_def(vec![col(2)], vec![col(1)]), window_def(vec![col(2)], vec![col(1)])],
        vec![row_number(0), row_number(1)],
    );

    let lp = build_windows(&mut st, scan(2), &sel, &[])?;
    let LogicalNode::Window(w) = &lp.node else {
        return Err(PgError::internal("expected a window node"));
    };
    assert_eq!(w.funcs.len(), 2);
    assert!(matches!(w.input.node, LogicalNode::Scan(_)));
    assert_eq!(lp.width(), 4);
    Ok(())
}

#[test]
fn longer_requirement_is_stacked_first() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    // Window 0: PARTITION BY b. Window 1: PARTITION BY b ORDER BY a (more keys, goes first).
    let sel = select(
        vec![window_def(vec![col(2)], Vec::new()), window_def(vec![col(2)], vec![col(1)])],
        vec![row_number(0), row_number(1)],
    );

    let lp = build_windows(&mut st, scan(2), &sel, &[])?;
    let LogicalNode::Window(top) = &lp.node else {
        return Err(PgError::internal("expected a window node"));
    };
    assert!(top.order_by.is_empty());
    assert_eq!(top.name, "w2");
    assert_eq!(top.funcs, vec![row_number(0)]);
    let LogicalNode::Window(inner) = &top.input.node else {
        return Err(PgError::internal("expected an inner window node"));
    };
    assert_eq!(inner.name, "w1");
    assert_eq!(inner.funcs, vec![row_number(1)]);
    Ok(())
}

#[test]
fn no_window_functions_leaves_input_unchanged() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let sel = select(vec![window_def(vec![col(2)], vec![col(1)])], Vec::new());

    let lp = build_windows(&mut st, scan(2), &sel, &[])?;
    assert_eq!(lp, scan(2));
    Ok(())
}

#[test]
fn distinct_window_function_is_rejected() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let mut bad = row_number(0);
    if let ExprKind::WindowFunc(wf) = &mut bad.kind {
        wf.distinct = true;
    }
    let sel = select(vec![window_def(vec![col(2)], Vec::new())], vec![bad]);

    match build_windows(&mut st, scan(2), &sel, &[]) {
        Ok(_) => Err(PgError::internal("DISTINCT window function was accepted")),
        Err(e) => {
            assert_eq!(e.sqlstate.code(), "0A000");
            assert_eq!(e.message, "DISTINCT is not implemented for window functions");
            Ok(())
        }
    }
}

#[test]
fn plan_window_adds_sort_for_unordered_child() -> Result<()> {
    let (env, oids) = testing::with_tables(&[("t", &[("a", 23), ("b", 23)])])?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let sel = select(vec![window_def(vec![col(2)], vec![col(1)])], vec![row_number(0)]);

    let lp = build_windows(&mut st, scan_of(oids[0], 2), &sel, &[])?;
    let node = crate::planner::plan_logical(&mut st, &lp)?;
    assert!(matches!(node.kind, NodeKind::WindowAgg(_)));
    assert_eq!(node.width(), 3);
    assert_eq!(node.vars.len(), 3);
    let kids = node.children();
    assert_eq!(kids.len(), 1);
    assert!(matches!(kids[0].kind, NodeKind::Sort(_)));
    Ok(())
}
