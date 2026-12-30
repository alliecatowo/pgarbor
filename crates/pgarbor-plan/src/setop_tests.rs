use super::*;

use pgarbor_catalog::testing;
use pgarbor_sql::ir::CastExpr;
use pgarbor_types::cast::CastContext;
use pgarbor_types::Datum;

use crate::append::Input;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalScan, ScanSource};
use crate::plan::{NodeKind, PlanNode, ResultNode};
use crate::scan_cost::Cost;
use crate::wanted::Equal;

fn konst(ty: TypeId) -> BoundExpr {
    BoundExpr { kind: ExprKind::Const(Datum::Null), ty, collation: 0 }
}

fn leaf_plan(names: &[&str], types: &[TypeId]) -> LogicalPlan {
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 0,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        })),
        vars: types.iter().map(|t| konst(*t)).collect(),
        out: names
            .iter()
            .zip(types.iter())
            .map(|(n, t)| OutCol { name: n.to_string(), ty: *t })
            .collect(),
        rels: Vec::new(),
        level: 0,
    }
}

fn phys_leaf(names: &[&str], types: &[TypeId], rows: f64) -> PlanNode {
    let out: Vec<OutCol> = names
        .iter()
        .zip(types.iter())
        .map(|(n, t)| OutCol { name: n.to_string(), ty: *t })
        .collect();
    let mut n = PlanNode::new(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), out);
    n.vars = types.iter().map(|t| konst(*t)).collect();
    n.est = crate::plan::Estimate { startup_cost: 0.0, total_cost: rows, rows, width: 8 };
    n
}

fn setop_kind(p: &LogicalPlan) -> Option<LogicalSetKind> {
    match &p.node {
        LogicalNode::SetOp(s) => Some(s.kind),
        _ => None,
    }
}

#[test]
fn union_all_wraps_setop_with_left_names() -> Result<()> {
    let l = leaf_plan(&["a", "b"], &[TypeId::INT4, TypeId::TEXT]);
    let r = leaf_plan(&["x", "y"], &[TypeId::INT4, TypeId::TEXT]);
    let p = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4, TypeId::TEXT], &[0; 2], l, r)?;
    assert_eq!(setop_kind(&p), Some(LogicalSetKind::UnionAll));
    let names: Vec<&str> = p.out.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["a", "b"]);
    assert_eq!(p.out[1].ty, TypeId::TEXT);
    assert!(p.rels.is_empty());
    Ok(())
}

#[test]
fn union_distinct_wraps_distinct_over_union_all() -> Result<()> {
    let l = leaf_plan(&["a", "b"], &[TypeId::INT4, TypeId::TEXT]);
    let r = leaf_plan(&["x", "y"], &[TypeId::INT4, TypeId::TEXT]);
    let p = wrap_setop(SetOpKind::Union, false, &[TypeId::INT4, TypeId::TEXT], &[0; 2], l, r)?;
    match &p.node {
        LogicalNode::Distinct(d) => {
            assert_eq!(d.key_slots, vec![0u32, 1u32]);
            assert!(!d.on);
            assert_eq!(setop_kind(&d.input), Some(LogicalSetKind::UnionAll));
        }
        _ => panic!("UNION must be a Distinct over a UnionAll"),
    }
    Ok(())
}

#[test]
fn intersect_and_except_map_to_setop_cmds() -> Result<()> {
    let types = [TypeId::INT4];
    let cases = [
        (SetOpKind::Intersect, false, SetOpCmd::Intersect),
        (SetOpKind::Intersect, true, SetOpCmd::IntersectAll),
        (SetOpKind::Except, false, SetOpCmd::Except),
        (SetOpKind::Except, true, SetOpCmd::ExceptAll),
    ];
    for (op, all, cmd) in cases {
        let l = leaf_plan(&["a"], &types);
        let r = leaf_plan(&["a"], &types);
        let p = wrap_setop(op, all, &types, &[], l, r)?;
        assert_eq!(setop_kind(&p), Some(LogicalSetKind::Setop(cmd)));
    }
    Ok(())
}

/// `SELECT 7, 7 UNION ALL SELECT ...`: the second column is not the first.
#[test]
fn equal_columns_of_the_left_input_stay_two_columns() -> Result<()> {
    let ty = TypeId::INT4;
    let left = || {
        let mut plan = leaf_plan(&["a", "b", "c"], &[ty, ty, ty]);
        plan.vars = vec![konst(ty), konst(ty), konst(ty)];
        plan
    };
    for all in [true, false] {
        for op in [SetOpKind::Union, SetOpKind::Intersect, SetOpKind::Except] {
            let vars = wrap_setop(op, all, &[ty, ty, ty], &[], left(), left())?.vars;
            assert!(vars[0] == konst(ty) && vars[1] != vars[0] && vars[2] != vars[0] && vars[2] != vars[1]);
        }
    }
    Ok(())
}

#[test]
fn mismatched_child_width_is_internal_error() {
    let l = leaf_plan(&["a", "b"], &[TypeId::INT4, TypeId::INT4]);
    let r = leaf_plan(&["a"], &[TypeId::INT4]);
    let res = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4, TypeId::INT4], &[0; 2], l, r);
    assert!(res.is_err());
}

#[test]
fn nested_unions_are_one_step() -> Result<()> {
    let leaf = |name: &str| leaf_plan(&[name], &[TypeId::INT4]);
    let count = |lp: &LogicalPlan, distinct: bool| {
        let mut leaves = Vec::new();
        match &lp.node {
            LogicalNode::SetOp(s) => union_leaves(s, distinct, &mut leaves),
            LogicalNode::Distinct(d) => match &d.input.node {
                LogicalNode::SetOp(s) => union_leaves(s, distinct, &mut leaves),
                _ => {}
            },
            _ => {}
        }
        leaves.len()
    };
    let union = |all, l, r| wrap_setop(SetOpKind::Union, all, &[TypeId::INT4], &[0; 1], l, r);
    assert_eq!(count(&union(true, union(true, leaf("a"), leaf("b"))?, leaf("c"))?, false), 3);
    // Duplicates are removed at the end, so an inner UNION need not do it.
    assert_eq!(count(&union(false, union(false, leaf("a"), leaf("b"))?, leaf("c"))?, true), 3);
    assert_eq!(count(&union(false, union(true, leaf("a"), leaf("b"))?, leaf("c"))?, true), 3);
    // Below UNION ALL the inner UNION counts.
    assert_eq!(count(&union(true, union(false, leaf("a"), leaf("b"))?, leaf("c"))?, false), 2);
    Ok(())
}

fn path(cost: Cost, rows: f64, width: f64) -> Rc<Path> {
    let make = Rc::new(|_: &mut PlannerState<'_>| Err(PgError::internal("not to be built")));
    Rc::new(Path { disabled: 0, cost, rows, width, order: Vec::new(), level: 0, parts: Vec::new(), prune: None, safe: false, workers: 0, make })
}

/// PostgreSQL 18.6: `SELECT unique1 FROM tenk1 UNION ALL SELECT fivethous FROM tenk1` costs 0.29..815.29, and merging the
/// same rows, the second ones sorted, 1109.68..1604.68.
#[test]
fn append_and_merge_append_cost_what_postgresql_says() {
    let near = |a: f64, b: f64| (a - b).abs() < 0.006;
    let by_index = path(Cost { startup: 0.285, total: 270.285 }, 10000.0, 4.0);
    let (cost, rows) = crate::append::append_cost(&[Rc::clone(&by_index), path(Cost { startup: 0.0, total: 445.0 }, 10000.0, 4.0)], false);
    assert!(near(cost.startup, 0.29) && near(cost.total, 815.29) && rows == 20000.0, "{cost:?}");
    let sorted = path(Cost { startup: 1109.386, total: 1134.386 }, 10000.0, 4.0);
    let (cost, rows) = crate::append::append_cost(&[by_index, sorted], true);
    assert!(near(cost.startup, 1109.68) && near(cost.total, 1604.68) && rows == 20000.0, "{cost:?}");
}
#[test]
fn differing_column_types_are_internal_error() {
    let a = phys_leaf(&["a"], &[TypeId::INT4], 1.0);
    let b = phys_leaf(&["a"], &[TypeId::TEXT], 1.0);
    assert!(check_same_row_shape(&a, &b).is_err());
    assert!(check_same_row_shape(&a, &a).is_ok());
}

#[test]
fn plan_union_all_of_three_selects_is_one_append() -> Result<()> {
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
    let a = leaf_plan(&["a"], &[TypeId::INT4]);
    let b = leaf_plan(&["b"], &[TypeId::INT4]);
    let c = leaf_plan(&["c"], &[TypeId::INT4]);
    let inner = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4], &[0; 1], a, b)?;
    let outer = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4], &[0; 1], inner, c)?;
    let node = crate::planner::plan_logical(&mut st, &outer)?;
    match &node.kind {
        NodeKind::Append(app) => assert_eq!(app.children.len(), 3),
        _ => panic!("UNION ALL must plan to Append"),
    }
    assert_eq!(node.out[0].name, "a");
    Ok(())
}

#[test]
fn has_outer_refs_detects_correlated_setop_child() {
    let mut lp = leaf_plan(&["a"], &[TypeId::INT4]);
    assert!(!has_outer_refs(&lp));
    if let LogicalNode::Scan(ref mut scan) = lp.node {
        scan.quals.push(BoundExpr::column(1, 1, 1, TypeId::INT4));
    }
    assert!(has_outer_refs(&lp));
}

#[test]
fn union_all_wraps_distinct_arms_with_select_subquery_scan() -> Result<()> {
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
    let mk_distinct = |rt: u32| {
        let mut lp = leaf_plan(&["q1", "q2"], &[TypeId::INT8, TypeId::INT8]);
        lp.vars = vec![
            BoundExpr::column(0, rt, 1, TypeId::INT8),
            BoundExpr::column(0, rt, 2, TypeId::INT8),
        ];
        let vars = lp.vars.clone();
        let out = lp.out.clone();
        LogicalPlan {
            node: LogicalNode::Distinct(Box::new(LogicalDistinct { input: lp, key_slots: vec![0, 1], on: false })),
            vars,
            out,
            rels: Vec::new(),
            level: 0,
        }
    };
    let left = mk_distinct(1);
    let right = mk_distinct(1);
    assert!(is_distinct_arm(&left));
    let union = wrap_setop(SetOpKind::Union, true, &[TypeId::INT8, TypeId::INT8], &[0, 0], left, right)?;
    let node = crate::planner::plan_logical(&mut st, &union)?;
    let NodeKind::Append(app) = &node.kind else { panic!("expected Append") };
    assert_eq!(app.children.len(), 2);
    for (idx, child) in app.children.iter().enumerate() {
        let NodeKind::Project(p) = &child.kind else { panic!("expected SubqueryScan Project wrapper") };
        let scan = p.scan.as_ref().expect("missing SubqueryScan metadata");
        assert!(!scan.merged);
        assert_eq!(scan.width, 2);
        let alias = &st.range_names[scan.level as usize][(scan.rt_index - 1) as usize].0;
        assert_eq!(alias, &format!("*SELECT* {}", idx + 1));
    }
    Ok(())
}

#[test]
fn union_all_gather_path_replaces_append_of_gathers_on_row_tie() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut options = PlanOptions::default();
    options.parallel.append = true;
    options.parallel.workers_per_gather = 2;
    options.parallel.leader_participation = true;
    options.parallel.setup_cost = 0.0;
    options.parallel.tuple_cost = 0.0;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options,
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    st.parallel_mode_ok = true;

    let mk_partial = |st: &PlannerState| {
        let mut p = Path::new(st, Cost { startup: 0.0, total: 70.68 }, 11.0, 4.0, |_st| Ok(phys_leaf(&["a"], &[TypeId::INT4], 11.0)));
        p.safe = true;
        p.workers = 2;
        Rc::new(p)
    };
    let pa1 = mk_partial(&st);
    let pa2 = mk_partial(&st);
    let g1 = crate::append::gather_path(&st, &pa1).ok_or_else(|| PgError::internal("expected g1"))?;
    let g2 = crate::append::gather_path(&st, &pa2).ok_or_else(|| PgError::internal("expected g2"))?;

    let mut r1 = Rel::new(false, Rc::new(Equal::default()));
    r1.consider_parallel = true;
    r1.add(Path { rows: 26.0, ..g1 });
    r1.add_partial(Path::clone(&pa1));
    let mut r2 = Rel::new(false, Rc::new(Equal::default()));
    r2.consider_parallel = true;
    r2.add(Path { rows: 26.0, ..g2 });
    r2.add_partial(Path::clone(&pa2));

    let shape = crate::append::Shape {
        vars: vec![konst(TypeId::INT4)],
        out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        ..crate::append::Shape::default()
    };
    let mut rel = crate::append::paths(&st, &[Input { rel: r1, keys: Vec::new() }, Input { rel: r2, keys: Vec::new() }], &Goal::default(), shape)?;
    let papath = rel.partial.first().cloned().ok_or_else(|| PgError::internal("expected partial append"))?;
    let mut gpath = crate::append::gather_path(&st, &papath).ok_or_else(|| PgError::internal("expected gather path"))?;
    if let Some(best) = rel.paths.first() {
        let old_rows = gpath.rows;
        gpath.rows = best.rows;
        gpath.cost.total += st.ctx.options.parallel.tuple_cost * (best.rows - old_rows);
    }
    rel.add(gpath);
    let best = rel.cheapest()?;
    let built = best.build(&mut st)?;
    assert_eq!(best.rows, 52.0);
    assert!(built.hints.deferred_gather.is_some());
    Ok(())
}

#[test]
fn setop_input_flattens_expr_over_union_all_but_keeps_implicit_coercion_wrapper() -> Result<()> {
    use pgarbor_sql::ir::{AccessNeeded, BoundSelect, RangeColumn, RangeEntry, TargetEntry};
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
    let mk_wrapped = |target: BoundExpr, written_alias: bool, alias: &str| {
        let sub_q = BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::SetOp(SetOpBody {
                op: SetOpKind::Union,
                all: true,
                left: Box::new(BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(BoundSelect {
                        target_list: vec![TargetEntry {
                            expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                            name: "x".into(),
                            junk: false,
                            origin: None,
                        }],
                        ..BoundSelect::empty()
                    })),
                    output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                }),
                right: Box::new(BoundQuery {
                    ctes: Vec::new(),
                    body: QueryBody::Select(Box::new(BoundSelect {
                        target_list: vec![TargetEntry {
                            expr: BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
                            name: "x".into(),
                            junk: false,
                            origin: None,
                        }],
                        ..BoundSelect::empty()
                    })),
                    output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
                    order_by: Vec::new(),
                    limit: None,
                    offset: None,
                    limit_with_ties: false,
                    limit_all: false,
                    locking: Vec::new(),
                }),
                types: vec![TypeId::INT4],
                collations: vec![0],
            }),
            output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let mut sel = BoundSelect::empty();
        sel.range_table.push(RangeEntry {
            alias: alias.into(),
            written_alias,
            visible: true,
            kind: RangeKind::Subquery { query: Box::new(sub_q) },
            columns: vec![RangeColumn { name: "x".into(), ty: TypeId::INT4, dropped: false, mark: Default::default() }],
            lateral: false,
            access: AccessNeeded::default(),
        });
        sel.from.push(FromItem::Range(1));
        let out_ty = target.ty;
        sel.target_list.push(TargetEntry { expr: target, name: "x".into(), junk: false, origin: None });
        BoundQuery {
            ctes: Vec::new(),
            body: QueryBody::Select(Box::new(sel)),
            output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: out_ty, origin: None }],
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        }
    };

    let mut st = PlannerState::new(&ctx);
    let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let explicit_cast = BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr {
            arg: col.clone(),
            plan: pgarbor_types::cast::plan_cast(&env, TypeId::INT4, TypeId::INT8, CastContext::Explicit)?,
            form: CoercionForm::Explicit,
        })),
        TypeId::INT8,
    );
    let implicit_cast = BoundExpr::new(
        ExprKind::Cast(Box::new(CastExpr {
            arg: col,
            plan: pgarbor_types::cast::plan_cast(&env, TypeId::INT4, TypeId::INT8, CastContext::Implicit)?,
            form: CoercionForm::Implicit,
        })),
        TypeId::INT8,
    );
    let p_flat = input(&mut st, &mk_wrapped(explicit_cast, true, "ss0"))?;
    let p_keep = input(&mut st, &mk_wrapped(implicit_cast, false, "unnamed_subquery"))?;
    assert_eq!(st.setop_inputs.get(&p_flat.level), Some(&true));
    assert_eq!(st.setop_inputs.get(&p_keep.level), Some(&false));
    Ok(())
}

#[test]
fn flatten_projected_union_all_pushes_outer_expr_into_inner_branches() -> Result<()> {
    use crate::logical::{LogicalProject, LogicalScan, ScanSource};
    use pgarbor_sql::ir::{OpExpr, OpRef};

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
    let op_ref = crate::index::op_ref(&env, 684, 0).ok_or_else(|| PgError::internal("missing int8pl"))?;
    let add = |l: BoundExpr, r: i64| {
        let op: OpRef = op_ref.clone();
        BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op, args: vec![l, BoundExpr::constant(Datum::Int8(r), TypeId::INT8)] })),
            TypeId::INT8,
        )
    };
    let scan_branch = |level: u32, delta: i64| {
        let scan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT8)],
            out: vec![OutCol { name: "ff".into(), ty: TypeId::INT8 }],
            rels: vec![1],
            level,
        };
        let expr = add(BoundExpr::column(0, 1, 1, TypeId::INT8), delta);
        LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject { input: scan, exprs: vec![expr.clone()], n_visible: 1, has_srf: false })),
            vars: vec![expr],
            out: vec![OutCol { name: "ff".into(), ty: TypeId::INT8 }],
            rels: vec![1],
            level,
        }
    };
    let inner = wrap_setop(SetOpKind::Union, true, &[TypeId::INT8], &[0], scan_branch(1, 2), scan_branch(2, 3))?;
    let sub_scan = LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::Subquery(inner),
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT8)],
        out: vec![OutCol { name: "ff".into(), ty: TypeId::INT8 }],
        rels: vec![1],
        level: 3,
    };
    let outer_expr = add(BoundExpr::column(0, 1, 1, TypeId::INT8), 1);
    let projected = LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject { input: sub_scan, exprs: vec![outer_expr.clone()], n_visible: 1, has_srf: false })),
        vars: vec![outer_expr],
        out: vec![OutCol { name: "x".into(), ty: TypeId::INT8 }],
        rels: vec![1],
        level: 3,
    };
    st.setop_inputs.insert(3, true);
    let mut flat = Vec::new();
    flatten_projected_union(&st, &projected, &mut flat);
    assert_eq!(flat.len(), 2);
    let expected_0 = add(add(BoundExpr::column(0, 1, 1, TypeId::INT8), 2), 1);
    let expected_1 = add(add(BoundExpr::column(0, 1, 1, TypeId::INT8), 3), 1);
    assert_eq!(flat[0].vars, vec![expected_0]);
    assert_eq!(flat[1].vars, vec![expected_1]);
    assert_eq!(flat[0].level, 1);
    assert_eq!(flat[1].level, 2);

    // When marked non-flattenable (e.g. implicit coercion wrapper), keep unflattened.
    st.setop_inputs.insert(3, false);
    let mut kept = Vec::new();
    flatten_projected_union(&st, &projected, &mut kept);
    assert_eq!(kept.len(), 1);
    Ok(())
}

#[test]
fn union_all_wraps_window_arms_with_select_subquery_scan() -> Result<()> {
    use crate::logical::LogicalWindow;
    use pgarbor_sql::ir::{FrameBound, FrameExclusion, FrameUnits};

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
    let mk_window = || {
        let input = leaf_plan(&["a"], &[TypeId::INT4]);
        let vars = vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)];
        let out = vec![OutCol { name: "min".into(), ty: TypeId::INT4 }];
        LogicalPlan {
            node: LogicalNode::Window(Box::new(LogicalWindow {
                input,
                name: "w1".into(),
                partition_by: Vec::new(),
                order_by: Vec::new(),
                units: FrameUnits::Range,
                start: FrameBound::UnboundedPreceding,
                end: FrameBound::CurrentRow,
                exclusion: FrameExclusion::NoOthers,
                frame_is_default: true,
                between: false,
                funcs: Vec::new(),
                run_condition: Vec::new(),
                top: true,
            })),
            vars,
            out,
            rels: Vec::new(),
            level: 0,
        }
    };
    let left = mk_window();
    let right = mk_window();
    assert!(is_window_arm(&left));
    let union = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4], &[0], left, right)?;
    let node = crate::planner::plan_logical(&mut st, &union)?;
    let NodeKind::Append(app) = &node.kind else { panic!("expected Append") };
    assert_eq!(app.children.len(), 2);
    for (idx, child) in app.children.iter().enumerate() {
        let NodeKind::Project(p) = &child.kind else { panic!("expected SubqueryScan Project wrapper") };
        let scan = p.scan.as_ref().expect("missing SubqueryScan metadata");
        assert!(!scan.merged);
        assert!(scan.copied);
        let alias = &st.range_names[scan.level as usize][(scan.rt_index - 1) as usize].0;
        assert_eq!(alias, &format!("*SELECT* {}", idx + 1));
    }
    Ok(())
}
