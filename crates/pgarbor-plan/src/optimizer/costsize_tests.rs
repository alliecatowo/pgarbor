use std::rc::Rc;

use super::super::pathnodes::RelOptInfo;
use super::super::relids::Relids;
use super::*;
use crate::plan::AggStrategy;

#[test]
fn nonpartial_paths_go_to_the_worker_with_the_least_work() {
    assert_eq!(append_nonpartial_cost(&[10.0, 7.0, 5.0, 3.0], 2), 13.0);
    assert_eq!(append_nonpartial_cost(&[10.0], 4), 10.0);
    assert_eq!(append_nonpartial_cost(&[], 4), 0.0);
}

#[test]
fn a_small_hash_table_has_one_batch() {
    let size = exec_choose_hash_table_size(1000.0, 8.0, false, 0, 8_388_608.0);
    assert_eq!((size.numbuckets, size.numbatches), (1024.0, 1.0));
    let size = exec_choose_hash_table_size(1_000_000.0, 100.0, false, 0, 8_388_608.0);
    assert!(size.numbatches > 1.0);
}

#[test]
fn cost_agg_matches_sorted_vs_hashed_startup_and_total() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let input = Cost { startup: 1.0, total: 10.0 };
    let agg = AggClauseCosts { trans_cost: QualCost { startup: 0.0, per_tuple: cpu_operator_cost() }, ..Default::default() };
    let in_cost = AggInputCost { disabled_nodes: 0, cost: input, tuples: 100.0, width: 8.0 };
    let sorted = cost_agg(
        &st,
        &AggCostParams {
            strategy: AggStrategy::Sorted,
            mixed: false,
            aggcosts: Some(&agg),
            num_group_cols: 2,
            num_groups: 10.0,
            num_trans: 1,
            quals: &[],
        },
        in_cost,
    )?;
    let hashed = cost_agg(
        &st,
        &AggCostParams {
            strategy: AggStrategy::Hashed,
            mixed: false,
            aggcosts: Some(&agg),
            num_group_cols: 2,
            num_groups: 10.0,
            num_trans: 1,
            quals: &[],
        },
        in_cost,
    )?;
    assert!((sorted.cost.total - hashed.cost.total).abs() < 1e-12);
    assert!(sorted.cost.startup < hashed.cost.startup);
    assert_eq!(sorted.rows, 10.0);
    let plain = cost_agg(
        &st,
        &AggCostParams {
            strategy: AggStrategy::Plain,
            mixed: false,
            aggcosts: Some(&agg),
            num_group_cols: 0,
            num_groups: 1.0,
            num_trans: 1,
            quals: &[],
        },
        in_cost,
    )?;
    assert_eq!(plain.rows, 1.0);
    assert_eq!(plain.cost.total, plain.cost.startup + cpu_tuple_cost());
    Ok(())
}

#[test]
fn estimate_num_groups_unwraps_computed_constant_phv() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    st.computed.insert(
        (0, 2),
        Rc::new(crate::placeholder::Computed {
            exprs: vec![(1, BoundExpr::constant(Datum::Int4(1), pgarbor_types::TypeId::INT4))],
            members: vec![1],
        }),
    );
    let lp = Rc::new(crate::logical::LogicalPlan {
        node: crate::logical::LogicalNode::Scan(Box::new(crate::logical::LogicalScan {
            rt_index: 1,
            source: crate::logical::ScanSource::OneRow,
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
    let mut p = super::super::initsplan::Problem {
        level: 0,
        entries: Vec::new(),
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1),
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
    let mut visible = super::super::initsplan::Visible::default();
    visible.insert(1, Relids::EMPTY);
    p.meet_computed(&st, &lp, &super::super::initsplan::Visible::default(), &mut visible);
    p.settle_computed(&visible)?;
    let root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let phv_col = BoundExpr::column(0, 2, 1, pgarbor_types::TypeId::INT4);
    let (groups, guess) = root.estimate_num_groups(&st, &[phv_col], 2550.0)?;
    assert_eq!((groups, guess), (1.0, false));
    Ok(())
}

#[test]
fn ranges_disjoint_without_column_stats_is_false() {
    let empty = join_size::Values { column: None, tuples: 10.0, rows: 10.0, unique: false };
    assert!(!PlannerInfo::ranges_disjoint(&empty, &empty));
}

#[test]
fn hash_bucket_stats_uses_simple_rel_filtered_rows() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec};
    use pgarbor_catalog::model::stats::{ColumnStats, RelationStats};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::partition::{BoundPositions, PartitionBound};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;

    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "p_parent".into(),
            owner: 10,
            kind: RelKind::PartitionedTable,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("b", pgarbor_types::TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_key: Some(PartitionKeySpec { strategy: b'l', items: vec![PartitionKeyItemSpec::column("b".into())] }),
                ..CreateTableExtra::default()
            },
        })
        .map(|_| ())
    })?;
    let parent_oid = env.snapshot().user_relations().find(|r| r.name == "p_parent").expect("parent").oid;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "p_child".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("b", pgarbor_types::TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_of: Some(PartitionOfSpec {
                    parent: parent_oid,
                    bound: PartitionBound::List(vec![Some("1".into())]),
                    positions: BoundPositions::default(),
                }),
                ..CreateTableExtra::default()
            },
        })
        .map(|_| ())
    })?;
    let child_oid = env.snapshot().user_relations().find(|r| r.name == "p_child").expect("child").oid;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.update_stats(parent_oid, |s| {
            s.tuples = 0.0;
            s.put_column(ColumnStats { attnum: 1, inherited: true, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() });
        })?;
        t.update_stats(child_oid, |s: &mut RelationStats| {
            s.pages = 1;
            s.tuples = 180.0;
            s.put_column(ColumnStats { attnum: 1, inherited: false, null_frac: 0.0, width: 4, distinct: -1.0, slots: Vec::new() });
        })
    })?;

    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    st.note_inherit_scan(0, 1);

    let table = crate::plan::TableRef {
        oid: parent_oid,
        schema: "public".into(),
        name: "p_parent".into(),
        alias: "t1".into(),
        ncols: 1,
        col_types: vec![pgarbor_types::TypeId::INT4],
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    };
    let eq = OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    let b1 = BoundExpr::column(0, 1, 1, pgarbor_types::TypeId::INT4);
    let b2 = BoundExpr::column(0, 2, 1, pgarbor_types::TypeId::INT4);
    let scan1 = crate::logical::LogicalScan {
        rt_index: 1,
        source: crate::logical::ScanSource::Table { table, is_virtual: false },
        quals: vec![BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: OpRef { op: 525, proc: 150, name: ">=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 }, args: vec![b1.clone(), BoundExpr::constant(Datum::Int4(125), pgarbor_types::TypeId::INT4)] })),
            pgarbor_types::TypeId::BOOL,
        )],
        policies: Vec::new(),
        with_rowid: false,
        system: Vec::new(),
        reads: None,
    };
    let lp = Rc::new(crate::logical::LogicalPlan {
        node: crate::logical::LogicalNode::Scan(Box::new(scan1)),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    });
    let clause = super::super::initsplan::Clause {
        expr: BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: eq, args: vec![b1, b2] })), pgarbor_types::TypeId::BOOL),
        required: Relids::one(1).with(2),
        relids: Relids::one(1).with(2),
        left: Relids::one(1),
        right: Relids::one(2),
        outer: Relids::EMPTY,
        joins: true,
        filters: false,
        constant: false,
        families: Rc::new(vec![1976]),
        hashes: true,
        security: 0,
        left_class: None,
        right_class: None,
        serial: 1,
        made_for: None,
        selectivity: None,
        has_clone: false,
        is_clone: false,
        incompatible: Relids::EMPTY,
    };
    let entry1 = super::super::initsplan::Entry {
        plan: (*lp).clone(),
        quals: Vec::new(),
        joins: vec![0],
        nulled_by: Relids::EMPTY,
        reads: Vec::new(),
        reads_directly: Relids::EMPTY,
        reads_all: Relids::EMPTY,
        read_by: Relids::EMPTY,
        rows: 60.0,
        node: None,
        others: Vec::new(),
        partial: Vec::new(),
        inherits: true,
    };
    let p = super::super::initsplan::Problem {
        level: 0,
        entries: vec![None, Some(entry1)],
        nulls: super::super::relids::NullSets::new(),
        base: Relids::one(1).with(2),
        outer: Relids::EMPTY,
        specials: Vec::new(),
        fixed: Relids::EMPTY,
        clauses: vec![clause],
        domains: Vec::new(),
        classes: Default::default(),
        ops: Default::default(),
        computed: Vec::new(),
        join_scopes: Vec::new(),
        seen: Default::default(),
        needed: Default::default(),
        needed_order: Vec::new(),
        security: 0,
        last_serial: 1,
        waiting: [Vec::new(), Vec::new(), Vec::new()],
        limits: (0, 0),
        shares: None,
        view: None,
    };
    let mut root = PlannerInfo::new(p, lp, &crate::paths::Goal::default());
    let inner_rel = root.add_rel(RelOptInfo::new(super::super::pathnodes::RelOptKind::Base, Relids::one(1), 60.0, 4.0));
    let outer_rel = root.add_rel(RelOptInfo::new(super::super::pathnodes::RelOptKind::Base, Relids::one(2), 180.0, 4.0));
    let inner_path = Path { rows: 60.0, ..root.blank_path(inner_rel, PathNode::Dummy) };
    let outer_path = Path { rows: 180.0, ..root.blank_path(outer_rel, PathNode::Dummy) };
    let (bucketsize, _) = root.hash_bucket_stats(&st, &[0], &outer_path, &inner_path, 1024.0)?;
    assert!((bucketsize - 1.0 / 60.0).abs() < 1e-6, "expected 1/60, got {bucketsize}");
    Ok(())
}

#[test]
fn is_subquery_scan_detects_planned_subquery_boundary() {
    use crate::plan::{AppendNode, NodeKind, PlanNode, ProjectNode, SubqueryScan};
    let leaf = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
    let mut sub_proj = ProjectNode::new(leaf.clone(), Vec::new());
    sub_proj.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 1, width: 1, merged: false, whole: true, copied: false }));
    let sub_node = PlanNode::new(NodeKind::Project(Box::new(sub_proj)), Vec::new());
    let outer = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(sub_node, Vec::new()))), Vec::new());
    let plain_path = Path {
        parent: 0,
        node: PathNode::Planned(Box::new(leaf)),
        relids: Relids::EMPTY,
        required_outer: Relids::EMPTY,
        ppi_clauses: Vec::new(),
        pathkeys: Vec::new(),
        rows: 1.0,
        width: 4.0,
        cost: Cost::default(),
        rescan: Cost::default(),
        disabled_nodes: 0,
        parallel_aware: false,
        parallel_safe: false,
        parallel_workers: 0,
    };
    let sub_path = Path { node: PathNode::Planned(Box::new(outer)), ..plain_path.clone() };
    assert!(!is_subquery_scan(&plain_path));
    assert!(is_subquery_scan(&sub_path));
}
