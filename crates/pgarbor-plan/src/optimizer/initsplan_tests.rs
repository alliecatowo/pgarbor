use super::*;
use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};

fn clause(expr: BoundExpr) -> Clause {
    Clause {
        expr,
        relids: Relids::EMPTY,
        required: Relids::EMPTY,
        incompatible: Relids::EMPTY,
        outer: Relids::EMPTY,
        filters: false,
        has_clone: false,
        is_clone: false,
        constant: false,
        security: 0,
        left: Relids::EMPTY,
        right: Relids::EMPTY,
        joins: false,
        families: Rc::new(Vec::new()),
        hashes: false,
        left_class: None,
        right_class: None,
        made_for: None,
        serial: 0,
        selectivity: None,
    }
}

fn subplan_expr(args: Vec<BoundExpr>, test: Option<BoundExpr>) -> BoundExpr {
    BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Exists,
            test: test.map(Box::new),
            ops: Vec::new(),
            eq_ops: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
            args,
        })),
        TypeId::BOOL,
    )
}

fn empty_problem(clauses: Vec<Clause>) -> Problem {
    Problem {
        level: 0,
        entries: Vec::new(),
        nulls: NullSets::new(),
        base: Relids::EMPTY,
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses,
        domains: Vec::new(),
        classes: Classes::default(),
        ops: Operators::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: HashMap::new(),
        needed: HashMap::new(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (8, 8),
        shares: None,
        view: None,
    }
}

#[test]
fn unmovable_plan_allows_outer_only_subplan_args() {
    let outer_col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let inner_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let inner = Relids::one(2);
    let problem = empty_problem(vec![
        clause(subplan_expr(vec![outer_col.clone()], None)),
        clause(subplan_expr(vec![inner_col.clone()], None)),
        clause(subplan_expr(vec![outer_col], Some(inner_col))),
    ]);
    assert!(!problem.unmovable_plan(0, inner));
    assert!(problem.unmovable_plan(1, inner));
    assert!(problem.unmovable_plan(2, inner));
}
