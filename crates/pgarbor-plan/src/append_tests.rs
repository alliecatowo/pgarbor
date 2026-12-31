use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::ResultNode;
use crate::wanted::Equal;
use pgarbor_catalog::testing;
use pgarbor_types::{Datum, TypeId};

fn mk_path(st: &PlannerState, cost: Cost, rows: f64, workers: u32, safe: bool) -> Rc<Path> {
    let mut p = Path::new(st, cost, rows, 4.0, |st| {
        let mut n = st.new_node(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        n.vars = vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)];
        Ok(n)
    });
    p.workers = workers;
    p.safe = safe;
    Rc::new(p)
}

#[test]
fn parallel_append_workers_and_cost_follow_pg_rules() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let mut options = PlanOptions::default();
    options.parallel.append = true;
    options.parallel.workers_per_gather = 4;
    options.parallel.leader_participation = true;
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

    let p1 = mk_path(&st, Cost { startup: 1.0, total: 20.0 }, 100.0, 2, true);
    let p2 = mk_path(&st, Cost { startup: 0.5, total: 10.0 }, 50.0, 1, true);
    assert_eq!(parallel_append_workers(&[Rc::clone(&p1), Rc::clone(&p2)], true, 4), 2);
    assert_eq!(append_nonpartial_cost(&[10.0, 7.0, 5.0, 3.0], 2), 13.0);

    let mut r1 = Rel::new(false, Rc::new(Equal::default()));
    r1.consider_parallel = true;
    r1.add(Path::clone(&p1));
    r1.add_partial(Path::clone(&p1));
    let mut r2 = Rel::new(false, Rc::new(Equal::default()));
    r2.consider_parallel = true;
    r2.add(Path::clone(&p2));
    r2.add_partial(Path::clone(&p2));

    let shape = Shape {
        vars: vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)],
        out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        ..Shape::default()
    };
    let rel = paths(&st, &[Input { rel: r1, keys: Vec::new() }, Input { rel: r2, keys: Vec::new() }], &Goal::default(), shape)?;
    assert!(rel.consider_parallel);
    assert!(!rel.partial.is_empty());
    let g = gather_path(&st, &rel.partial[0]);
    assert!(g.is_some());
    let built = g.ok_or_else(|| PgError::internal("expected gather path"))?.build(&mut st)?;
    assert!(built.hints.deferred_gather.is_some());
    Ok(())
}

#[test]
fn first_rows_append_and_merge_append_include_fractional_paths() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let key = SortKeySpec {
        expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    };
    let mk_ordered = |startup: f64, total: f64| {
        let mut p = Path::clone(&mk_path(&st, Cost { startup, total }, 100.0, 0, false));
        p.order = vec![key.clone()];
        p
    };
    // Three non-dominated paths when first_rows=true:
    // - startup=0,   total=100 (quickest startup)
    // - startup=10,  total=50  (cheapest at fraction=0.25: 10 + 0.25*40 = 20 vs 25 vs 36.25)
    // - startup=30,  total=45  (cheapest total)
    let mut r1 = Rel::new(true, Rc::new(Equal::default()));
    r1.add(mk_ordered(0.0, 100.0));
    r1.add(mk_ordered(10.0, 50.0));
    r1.add(mk_ordered(30.0, 45.0));
    let mut r2 = Rel::new(true, Rc::new(Equal::default()));
    r2.add(mk_ordered(0.0, 100.0));
    r2.add(mk_ordered(10.0, 50.0));
    r2.add(mk_ordered(30.0, 45.0));

    let goal = Goal { order: vec![key.clone()], fraction: 0.25, ..Goal::default() };
    let shape = Shape {
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4)],
        out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        rels: vec![1],
        ..Shape::default()
    };
    let rel = paths(
        &st,
        &[Input { rel: r1, keys: vec![key.clone()] }, Input { rel: r2, keys: vec![key.clone()] }],
        &goal,
        shape,
    )?;
    // Unordered Append picks the fractional subpaths (startup=10 each -> total=100+1.0, startup=10).
    let frac_unordered = rel.paths.iter().any(|p| p.order.is_empty() && (p.cost.startup - 10.0).abs() < 1e-9);
    assert!(frac_unordered, "expected fractional unordered Append path, got {:?}", rel.paths);
    // Merge Append picks the fractional subpaths (startup=10 each -> sum=20 + compare startup).
    let ordered_paths: Vec<&Rc<Path>> = rel.paths.iter().filter(|p| p.order.as_slice() == std::slice::from_ref(&key)).collect();
    assert_eq!(ordered_paths.len(), 3, "expected total, startup, and fractional Merge Append paths: {ordered_paths:?}");
    let mut startups: Vec<f64> = ordered_paths.iter().map(|p| p.cost.startup).collect();
    startups.sort_by(f64::total_cmp);
    assert!(startups[1] > startups[0] + 15.0 && startups[2] > startups[1] + 35.0, "expected distinct startup/fractional/total Merge Append costs: {startups:?}");
    Ok(())
}

#[test]
fn parallel_append_sorts_partial_subpaths_by_descending_startup() -> Result<()> {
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
    let low = Path::new(&st, Cost { startup: 1.0, total: 10.0 }, 10.0, 4.0, |st| {
        let mut n = st.new_node(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        n.vars = vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)];
        Ok(n)
    });
    let high = Path::new(&st, Cost { startup: 5.0, total: 20.0 }, 20.0, 4.0, |st| {
        let mut n = st.new_node(
            NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
            vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        );
        n.vars = vec![BoundExpr::constant(Datum::Int4(2), TypeId::INT4)];
        Ok(n)
    });
    let shape = Rc::new(Shape {
        vars: vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)],
        out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
        ..Shape::default()
    });
    let p = parallel_append(&st, Vec::new(), vec![Rc::new(low), Rc::new(high)], 2, true, &shape);
    let node = p.build(&mut st)?;
    let NodeKind::Append(app) = node.kind else {
        return Err(PgError::internal("expected Append"));
    };
    assert_eq!(app.children.len(), 2);
    assert_eq!(app.children[0].est.startup_cost, 5.0);
    assert_eq!(app.children[1].est.startup_cost, 1.0);
    Ok(())
}
