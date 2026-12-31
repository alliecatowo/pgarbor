use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalNode, LogicalPlan, LogicalScan, ScanSource};
use crate::optimizer::pathnodes::RelOptInfo;
use crate::optimizer::pathnodes::RelOptKind;
use std::rc::Rc;

#[test]
fn join_is_legal_rejects_outer_join_lateral_cycle() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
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
        rels: Vec::new(),
        level: 0,
    });
    let p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2).with(3),
        outer: Relids::EMPTY,
        specials: vec![Special {
            kind: Kind::Left,
            id: 4,
            min_left: Relids::one(1),
            read_left: Relids::one(1),
            min_right: Relids::one(2),
            left: Relids::one(1),
            right: Relids::one(2),
            above_left: Relids::EMPTY,
            above_right: Relids::EMPTY,
            below_left: Relids::EMPTY,
            below_right: Relids::EMPTY,
            strict: false,
            unique: None,
        }],
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let r1 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0));
    let mut r3_info = RelOptInfo::new(RelOptKind::Base, Relids::one(3), 1.0, 4.0);
    r3_info.lateral_relids = Relids::one(4);
    let r3 = root.add_rel(r3_info);
    assert!(root.join_is_legal(&st, r1, r3)?.is_none());
    Ok(())
}

#[test]
fn has_join_restriction_ignores_read_by_on_joinrel() -> Result<()> {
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
        rels: Vec::new(),
        level: 0,
    });
    let mk_entry = |read_by: Relids| {
        Some(super::super::initsplan::Entry {
            plan: (*lp).clone(),
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by,
            rows: 1.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })
    };
    let p = Problem {
        level: 0,
        entries: vec![None, mk_entry(Relids::one(3)), mk_entry(Relids::EMPTY), mk_entry(Relids::EMPTY)],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2).with(3),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 0,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let r1 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(1), 1.0, 4.0));
    let r12 = root.add_rel(RelOptInfo::new(RelOptKind::Join, Relids::one(1).with(2), 1.0, 8.0));
    assert!(root.has_join_restriction(r1));
    assert!(!root.has_join_restriction(r12));
    Ok(())
}
