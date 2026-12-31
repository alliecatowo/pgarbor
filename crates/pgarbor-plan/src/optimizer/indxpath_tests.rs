use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::optimizer::initsplan::{Entry, Problem};
use crate::optimizer::pathnodes::{RelOptInfo, RelOptKind};

#[test]
fn get_loop_count_skips_dummy_and_uses_parent_rel_rows() -> Result<()> {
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
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_entry = |rows| {
        Some(Entry {
            plan: (*lp).clone(),
            quals: Vec::new(),
            joins: Vec::new(),
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })
    };
    let p = Problem {
        level: 0,
        entries: vec![None, mk_entry(1.0), mk_entry(25.0), mk_entry(50.0)],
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
    let r2 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(2), 12.0, 8.0));
    root.join_rel_hash.insert(Relids::one(2), r2);
    root.mark_dummy_rel(r2);
    let r3 = root.add_rel(RelOptInfo::new(RelOptKind::Base, Relids::one(3), 8.0, 8.0));
    root.join_rel_hash.insert(Relids::one(3), r3);
    // Dummy rel 2 must be ignored instead of falling back to entry.rows (25.0),
    // and non-dummy rel 3 uses parent rel rows (8.0) rather than stale entry.rows (50.0).
    assert_eq!(root.get_loop_count(&st, 1, Relids::one(2))?, 1.0);
    assert_eq!(root.get_loop_count(&st, 1, Relids::one(2).with(3))?, 8.0);
    // Active parent_outer_rows frame raises child loop count (8.0 -> 20.0) without shrinking it.
    {
        let mut frame = std::collections::HashMap::new();
        frame.insert((0, 3), 20.0);
        let _guard = crate::partitionwise::push_parent_rows_for_test(frame);
        assert_eq!(root.get_loop_count(&st, 1, Relids::one(3))?, 20.0);
    }
    {
        let mut frame = std::collections::HashMap::new();
        frame.insert((0, 3), 3.0);
        let _guard = crate::partitionwise::push_parent_rows_for_test(frame);
        assert_eq!(root.get_loop_count(&st, 1, Relids::one(3))?, 8.0);
    }
    Ok(())
}

#[test]
fn reads_dropped_semijoin_col_drops_non_key_and_keeps_key() -> Result<()> {
    use super::super::initsplan::{Clause, Special, UniqueBy};
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let lp = Rc::new(LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_clause = |expr: BoundExpr, relids: Relids| Clause {
        expr,
        relids,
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
        joins: true,
        families: Rc::from([]),
        hashes: true,
        left_class: None,
        right_class: None,
        made_for: None,
        serial: 0,
        selectivity: None,
    };
    let kept_col = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let same_col = BoundExpr::column(0, 2, 2, TypeId::INT4);
    let dropped_col = BoundExpr::column(0, 3, 1, TypeId::INT4);
    let mk_special = |hashes: bool| Special {
        kind: Kind::Semi,
        id: 0,
        min_left: Relids::one(1),
        read_left: Relids::one(1),
        min_right: Relids::one(2).with(3),
        left: Relids::one(1),
        right: Relids::one(2).with(3),
        above_left: Relids::EMPTY,
        above_right: Relids::EMPTY,
        below_left: Relids::EMPTY,
        below_right: Relids::EMPTY,
        strict: true,
        unique: Some(UniqueBy {
            exprs: vec![kept_col.clone()],
            ops: vec![0],
            sorts: false,
            hashes,
            same: vec![same_col.clone()],
        }),
    };
    let mk_root = |hashes: bool| {
        let p = Problem {
            level: 0,
            entries: vec![None, None, None, None],
            nulls: super::super::relids::NullSets::new(),
            base: Relids::one(1).with(2).with(3),
            outer: Relids::EMPTY,
            specials: vec![mk_special(hashes)],
            fixed: Relids::EMPTY,
            clauses: vec![
                mk_clause(kept_col.clone(), Relids::one(1).with(2)),
                mk_clause(same_col.clone(), Relids::one(1).with(2)),
                mk_clause(dropped_col.clone(), Relids::one(1).with(3)),
            ],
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
        let _ = &env;
        PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default())
    };
    let hash_root = mk_root(true);
    let rhs = Relids::one(2).with(3);
    assert!(!hash_root.reads_dropped_semijoin_col(1, 0, rhs));
    assert!(!hash_root.reads_dropped_semijoin_col(1, 1, rhs));
    assert!(hash_root.reads_dropped_semijoin_col(1, 2, rhs));
    // When `by.hashes` is false (`DistinctNode` fallback keeps all input vars), do not reject.
    let sort_root = mk_root(false);
    assert!(!sort_root.reads_dropped_semijoin_col(1, 2, rhs));
    Ok(())
}

#[test]
fn get_baserel_parampathinfo_skips_redundant_broken_const_ec_join() -> Result<()> {
    use super::super::initsplan::Entry;
    use pgarbor_types::Datum;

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
            rt_index: 1,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    });
    let mk_entry = |quals: Vec<usize>, joins: Vec<usize>| {
        Some(Entry {
            plan: (*lp).clone(),
            quals,
            joins,
            nulled_by: Relids::EMPTY,
            reads: Vec::new(),
            reads_directly: Relids::EMPTY,
            reads_all: Relids::EMPTY,
            read_by: Relids::EMPTY,
            rows: 1.0,
            node: None,
            others: Vec::new(),
            partial: Vec::new(),
            inherits: false,
        })
    };
    let mut p = Problem {
        level: 0,
        entries: vec![None, mk_entry(vec![], vec![0]), mk_entry(vec![1], vec![0])],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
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
    let ec1_f1 = BoundExpr::column(0, 1, 2, TypeId::INT8);
    let ss1_x = BoundExpr::column(0, 2, 1, TypeId::INT8);
    let c42 = BoundExpr::constant(Datum::Int8(42), TypeId::INT8);
    let join_expr = super::super::equivclass::operation(&env, 410, 0, ss1_x.clone(), ec1_f1)
        .ok_or_else(|| PgError::internal("missing int8eq"))?;
    let const_expr = super::super::equivclass::operation(&env, 410, 0, ss1_x, c42)
        .ok_or_else(|| PgError::internal("missing int8eq"))?;
    let j = p.condition(&st, join_expr, Relids::one(1).with(2));
    let k = p.condition(&st, const_expr, Relids::one(2));
    assert!(p.equate(&st, j, 0)?.is_none());
    assert!(p.equate(&st, k, 0)?.is_none());
    p.clauses[0].left_class = Some(0);
    p.clauses[0].right_class = Some(0);
    p.clauses[1].left_class = Some(0);
    p.clauses[1].right_class = Some(0);
    p.entries[1].as_mut().expect("e1").joins = vec![0];
    p.entries[2].as_mut().expect("e2").joins = vec![0];
    p.entries[2].as_mut().expect("e2").quals = vec![1];
    let root = PlannerInfo::new(p, Rc::clone(&lp), &crate::paths::Goal::default());
    // Rel 2 already has `ss1.x = 42` in the same has_const EC -> join clause 0 is redundant.
    assert!(root.redundant_with_ec_const(0, 2, Relids::one(2)));
    // Rel 1 has no base qual from that EC -> join clause 0 must NOT be dropped (equivclass:210).
    assert!(!root.redundant_with_ec_const(0, 1, Relids::one(1)));
    Ok(())
}

#[path = "indxpath_tests_more.rs"]
mod more;
