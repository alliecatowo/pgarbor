use super::prepjointree_helpers::{collect_anti_ids, null_unread_in_tableless};
use crate::plan::PlanNode;
use pgarbor_sql::ir::{NullTest, SubLinkKind};

use super::*;
use pgarbor_types::Datum;

#[test]
fn entry_table_accepts_sample_scan_when_not_preplanned() {
    let table = TableRef {
        oid: 16385,
        schema: "public".into(),
        name: "prt1".into(),
        alias: "t2".into(),
        ncols: 1,
        col_types: vec![TypeId::INT4],
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    };
    let sample = pgarbor_sql::ir::TableSample {
        method: pgarbor_sql::ir::SampleMethod::System,
        percent: BoundExpr::constant(Datum::Float4(10.0), TypeId::FLOAT4),
        repeatable: None,
    };
    let entry = Entry {
        plan: LogicalPlan {
            node: LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
                rt_index: 2,
                source: ScanSource::Sample { table: table.clone(), sample: Box::new(sample) },
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![2],
            level: 0,
        },
        quals: Vec::new(),
        joins: Vec::new(),
        nulled_by: Relids::EMPTY,
        reads: Vec::new(),
        reads_directly: Relids::EMPTY,
        reads_all: Relids::EMPTY,
        read_by: Relids::EMPTY,
        rows: 1.0,
        node: None,
        others: Vec::new(),
        partial: Vec::new(),
        inherits: true,
    };
    assert_eq!(entry.table().map(|t| t.oid), Some(16385));
}

#[test]
fn drop_redundant_nullability_quals_strips_forced_null_above_antijoin() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut nulls = NullSets::new();
    let t2_nulled_by_1 = nulls.index(2, Relids::one(1));
    let t3_nulled_by_1_2 = nulls.index(3, Relids::one(1).with(2));
    let p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls,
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
    let is_null = |rt: u32| {
        BoundExpr::new(
            ExprKind::NullTest(Box::new(NullTest {
                arg: BoundExpr::column(0, rt, 1, TypeId::INT4),
                is_null: true,
                row_semantics: false,
            })),
            TypeId::BOOL,
        )
    };
    let mut tree = Tree::Where {
        input: Box::new(Tree::Join {
            kind: Kind::Anti,
            left: Box::new(Tree::Entry(1)),
            right: Box::new(Tree::Join {
                kind: Kind::Left,
                left: Box::new(Tree::Entry(2)),
                right: Box::new(Tree::Entry(3)),
                quals: Vec::new(),
                id: 2,
                list: None,
            }),
            quals: Vec::new(),
            id: 1,
            list: None,
        }),
        quals: vec![is_null(t2_nulled_by_1), is_null(t3_nulled_by_1_2)],
    };
    let _ = env;
    let anti = collect_anti_ids(&tree);
    assert_eq!(anti, Relids::one(1));
    p.drop_redundant_nullability_quals(&mut tree, anti);
    assert!(matches!(tree, Tree::Join { kind: Kind::Anti, id: 1, .. }));
    Ok(())
}

fn make_eq(env: &pgarbor_catalog::CatalogEnv, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = crate::index::op_ref(env, 96, 0).expect("int4eq");
    BoundExpr::new(
        ExprKind::Op(Box::new(pgarbor_sql::ir::OpExpr { op, args: vec![l, r] })),
        TypeId::BOOL,
    )
}

#[test]
fn reduce_outer_joins_reduces_nested_left_joins_and_strips_nulls() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut nulls = NullSets::new();
    let t3_n1 = nulls.index(3, Relids::one(1));
    let t5_n2 = nulls.index(5, Relids::one(2));
    let mut p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls,
        base: Relids::one(2).with(3).with(4).with(5),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: vec![
            (Relids::one(2).with(3), 1),
            (Relids::one(4).with(5), 2),
            (Relids::one(2).with(3).with(4).with(5), 3),
        ],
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
    // (t2 LJ_1 t3) LJ_3 (t4 LJ_2 t5 ON t4.c2 = t5.c1) ON t3.c2 = t5.c1
    // mirrors join.out:3342; the outer LEFT JOIN's ON qual is strict on t5, reducing LJ_2 to INNER.
    let inner_rhs = Tree::Join {
        kind: Kind::Left,
        left: Box::new(Tree::Entry(4)),
        right: Box::new(Tree::Entry(5)),
        quals: vec![make_eq(
            &env,
            BoundExpr::column(0, 4, 2, TypeId::INT4),
            BoundExpr::column(0, 5, 1, TypeId::INT4),
        )],
        id: 2,
        list: None,
    };
    let lhs = Tree::Join {
        kind: Kind::Left,
        left: Box::new(Tree::Entry(2)),
        right: Box::new(Tree::Entry(3)),
        quals: vec![make_eq(
            &env,
            BoundExpr::column(0, 2, 3, TypeId::INT4),
            BoundExpr::column(0, 3, 1, TypeId::INT4),
        )],
        id: 1,
        list: None,
    };
    let mut tree = Tree::Join {
        kind: Kind::Left,
        left: Box::new(lhs),
        right: Box::new(inner_rhs),
        quals: vec![make_eq(
            &env,
            BoundExpr::column(0, t3_n1, 2, TypeId::INT4),
            BoundExpr::column(0, t5_n2, 1, TypeId::INT4),
        )],
        id: 3,
        list: None,
    };
    let mut visible = Visible::from([(2, Relids::EMPTY), (3, Relids::one(1).with(3)), (4, Relids::one(3)), (5, Relids::one(2).with(3))]);
    let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
    assert_eq!(inner_reduced, Relids::one(2));
    assert!(partial_reduced.is_empty());
    p.strip_reduced_nulls(&mut tree, &mut visible, inner_reduced, &partial_reduced)?;
    assert_eq!(visible.get(&5).copied(), Some(Relids::one(3)));
    assert!(!p.join_scopes.iter().any(|(_, jid)| *jid == 2));
    match &tree {
        Tree::Join { kind: Kind::Left, left, right, quals, id: 3, .. } => {
            assert!(matches!(left.as_ref(), Tree::Join { kind: Kind::Left, id: 1, .. }));
            assert!(matches!(right.as_ref(), Tree::Join { kind: Kind::Inner, id: 0, .. }));
            let mut cols = Vec::new();
            quals[0].collect_columns(0, &mut cols);
            assert_eq!(p.nulls.joins(cols[1].rt_index), Relids::EMPTY);
        }
        other => panic!("unexpected tree after reduction: {other:?}"),
    }
    Ok(())
}

#[test]
fn reduce_outer_joins_reduces_left_to_anti_via_pushed_down_rhs_qual() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut nulls = NullSets::new();
    let t2_n1 = nulls.index(2, Relids::one(1));
    let p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls,
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: vec![(Relids::one(1).with(2), 1)],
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
    // Mirrors join.out:11457: `t1 LEFT JOIN t2 ON t2.a = 1 WHERE t2.a IS NULL`
    // after `t2.a = 1` has been pushed down into `t2`.
    let mut tree = Tree::Where {
        input: Box::new(Tree::Join {
            kind: Kind::Left,
            left: Box::new(Tree::Entry(1)),
            right: Box::new(Tree::Where {
                input: Box::new(Tree::Entry(2)),
                quals: vec![make_eq(
                    &env,
                    BoundExpr::column(0, 2, 1, TypeId::INT4),
                    BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                )],
            }),
            quals: Vec::new(),
            id: 1,
            list: None,
        }),
        quals: vec![BoundExpr::new(
            ExprKind::NullTest(Box::new(NullTest {
                arg: BoundExpr::column(0, t2_n1, 1, TypeId::INT4),
                is_null: true,
                row_semantics: false,
            })),
            TypeId::BOOL,
        )],
    };
    let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
    assert!(inner_reduced.is_empty());
    assert!(partial_reduced.is_empty());
    let anti = collect_anti_ids(&tree);
    assert_eq!(anti, Relids::one(1));
    p.drop_redundant_nullability_quals(&mut tree, anti);
    assert!(matches!(tree, Tree::Join { kind: Kind::Anti, id: 1, .. }));
    Ok(())
}

#[test]
fn reduce_outer_joins_reduces_left_via_any_subplan_testexpr() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut nulls = NullSets::new();
    let b_n1 = nulls.index(2, Relids::one(1));
    let p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls,
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: vec![(Relids::one(1).with(2), 1)],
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
    // Mirrors join.out:6631: strict column in ANY SubPlan Row testexpr (even alongside volatile random())
    // reduces LEFT JOIN to INNER.
    let eq_op = crate::index::op_ref(&env, 96, 0).expect("int4eq");
    let test = BoundExpr::new(
        ExprKind::Row(Box::new(pgarbor_sql::ir::RowExpr {
            args: vec![
                BoundExpr::column(0, b_n1, 2, TypeId::INT4),
                BoundExpr::bool_const(true),
            ],
            names: Vec::new(),
            explicit_cast: false,
            join_alias: None,
            version: None,
        })),
        TypeId::of(0),
    );
    let sp = BoundExpr::new(
        ExprKind::SubPlan(Box::new(pgarbor_sql::ir::SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Any,
            test: Some(Box::new(test)),
            ops: vec![eq_op.clone(), eq_op],
            eq_ops: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
            args: Vec::new(),
        })),
        TypeId::BOOL,
    );
    let mut tree = Tree::Where {
        input: Box::new(Tree::Join {
            kind: Kind::Left,
            left: Box::new(Tree::Entry(1)),
            right: Box::new(Tree::Entry(2)),
            quals: Vec::new(),
            id: 1,
            list: None,
        }),
        quals: vec![sp],
    };
    let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
    assert_eq!(inner_reduced, Relids::one(1));
    assert!(partial_reduced.is_empty());
    assert!(matches!(tree, Tree::Where { input, .. } if matches!(input.as_ref(), Tree::Join { kind: Kind::Inner, id: 0, .. })));
    Ok(())
}

#[test]
fn reduce_outer_joins_reduces_full_join_to_left_and_swaps_for_right() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut nulls = NullSets::new();
    let b_n1 = nulls.index(2, Relids::one(1));
    let mut p = Problem {
        level: 0,
        entries: Vec::new(),
        nulls,
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: Vec::new(),
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: vec![(Relids::one(1).with(2), 1)],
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
    let mut tree = Tree::Where {
        input: Box::new(Tree::Join {
            kind: Kind::Full,
            left: Box::new(Tree::Entry(1)),
            right: Box::new(Tree::Entry(2)),
            quals: Vec::new(),
            id: 1,
            list: None,
        }),
        quals: vec![make_eq(
            &env,
            BoundExpr::column(0, b_n1, 1, TypeId::INT4),
            BoundExpr::constant(Datum::Int4(5), TypeId::INT4),
        )],
    };
    let mut visible = Visible::from([(1, Relids::one(1)), (2, Relids::one(1))]);
    let (inner_reduced, partial_reduced) = p.reduce_outer_joins(&mut tree)?;
    assert!(inner_reduced.is_empty());
    assert_eq!(partial_reduced, vec![(1, Relids::one(2))]);
    p.strip_reduced_nulls(&mut tree, &mut visible, inner_reduced, &partial_reduced)?;
    assert_eq!(visible.get(&1).copied(), Some(Relids::one(1)));
    assert_eq!(visible.get(&2).copied(), Some(Relids::EMPTY));
    match &tree {
        Tree::Where { input, .. } => match input.as_ref() {
            Tree::Join { kind: Kind::Left, left, right, id: 1, .. } => {
                assert!(matches!(left.as_ref(), Tree::Entry(2)));
                assert!(matches!(right.as_ref(), Tree::Entry(1)));
            }
            other => panic!("expected swapped left join, got {other:?}"),
        },
        other => panic!("unexpected tree: {other:?}"),
    }
    Ok(())
}

#[test]
fn null_unread_in_tableless_replaces_deferred_outer_col_and_keeps_needed() {
    use crate::plan::{LimitNode, NodeKind, OutCol, ProjectNode, ResultNode};
    let outer1 = BoundExpr::column(1, 1, 1, TypeId::INT4);
    let outer2 = BoundExpr::column(1, 1, 2, TypeId::INT8);
    let one_row = PlanNode::new(
        NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }),
        Vec::new(),
    );
    let out = vec![
        OutCol { name: "a".into(), ty: TypeId::INT4 },
        OutCol { name: "b".into(), ty: TypeId::INT8 },
    ];
    let mut proj = PlanNode::new(
        NodeKind::Project(Box::new(ProjectNode::new(one_row, vec![outer1.clone(), outer2.clone()]))),
        out.clone(),
    );
    proj.vars = vec![outer1.clone(), outer2.clone()];
    let mut limit = PlanNode::new(
        NodeKind::Limit(Box::new(LimitNode {
            input: proj,
            count: Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
            offset: None,
            with_ties: false,
            ties_keys: Vec::new(),
        })),
        out,
    );
    limit.vars = vec![outer1.clone(), outer2.clone()];
    let mut needed = std::collections::HashMap::new();
    needed.insert((2u32, 2i16), Relids::one(3));
    let nulled = null_unread_in_tableless(&mut limit, 2, &needed);
    assert_eq!(nulled, vec![(0, BoundExpr::null(TypeId::INT4))]);
    assert_eq!(limit.vars, vec![BoundExpr::null(TypeId::INT4), outer2.clone()]);
    let NodeKind::Limit(l) = &limit.kind else { unreachable!() };
    let NodeKind::Project(p) = &l.input.kind else { unreachable!() };
    assert_eq!(p.exprs, vec![BoundExpr::null(TypeId::INT4), outer2]);
}
