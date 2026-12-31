use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::optimizer::initsplan::{Clause, Problem};
use crate::optimizer::pathnodes::{AppendPath, JoinPath, PathNode, PlannerInfo, RelOptInfo, RelOptKind};
use pgarbor_common::Result;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::TypeId;

fn mk_clause(serial: usize) -> Clause {
    Clause {
        expr: BoundExpr::bool_const(true),
        relids: Relids::one(1).with(2),
        required: Relids::one(1).with(2),
        incompatible: Relids::EMPTY,
        outer: Relids::EMPTY,
        filters: false,
        has_clone: false,
        is_clone: false,
        constant: false,
        security: 0,
        left: Relids::one(1),
        right: Relids::one(2),
        joins: true,
        families: Rc::new(Vec::new()),
        hashes: false,
        left_class: None,
        right_class: None,
        made_for: None,
        serial,
        selectivity: None,
    }
}

#[test]
fn param_path_clause_serials_collects_joins_wrappers_and_intersects_append() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let _ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 0,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    });
    let p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: vec![mk_clause(10), mk_clause(20), mk_clause(30)],
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 30,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut info = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let r1 = info.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(2), 1.0, 4.0));
    let mut p_scan1 = info.blank_path(r1, PathNode::Dummy);
    p_scan1.required_outer = Relids::one(1);
    p_scan1.ppi_clauses = vec![0, 1];
    let mut p_scan2 = info.blank_path(r1, PathNode::Dummy);
    p_scan2.required_outer = Relids::one(1);
    p_scan2.ppi_clauses = vec![1, 2];
    let p_scan1 = Rc::new(p_scan1);
    let p_scan2 = Rc::new(p_scan2);
    // Unparameterized path yields no serials.
    let p_unparam = info.blank_path(r1, PathNode::Dummy);
    assert!(info.param_path_clause_serials(&p_unparam).is_empty());
    // Wrapper recurses through Material.
    let mut mat = info.blank_path(r1, PathNode::Material(Rc::clone(&p_scan1)));
    mat.required_outer = Relids::one(1);
    assert_eq!(info.param_path_clause_serials(&mat), vec![10, 20]);
    // Append intersects serials across subpaths.
    let mut app = info.blank_path(r1, PathNode::Append(AppendPath {
        subpaths: vec![Rc::clone(&p_scan1), Rc::clone(&p_scan2)],
        first_partial_path: 2,
        limit_tuples: -1.0,
    }));
    app.required_outer = Relids::one(1);
    assert_eq!(info.param_path_clause_serials(&app), vec![20]);
    // Join unions outer, inner, and joinrestrictinfo serials.
    let mut join = info.blank_path(r1, PathNode::NestLoop(JoinPath {
        jointype: JoinType::Inner,
        inner_unique: false,
        outer: p_scan1,
        inner: p_scan2,
        joinrestrictinfo: vec![2],
    }));
    join.required_outer = Relids::one(1);
    assert_eq!(info.param_path_clause_serials(&join), vec![10, 20, 30]);
    let _ = TypeId::INT4;
    Ok(())
}
