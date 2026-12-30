use super::fmt_render::{json_write, node_val};
use super::Val;

#[test]
fn json_string_lists_stay_on_one_line() {
    let mut out = String::new();
    json_write(&Val::Arr(vec![Val::Str("a".into()), Val::Str("b".into())]), 0, &mut out);
    assert_eq!(out, "[\"a\", \"b\"]");
}

#[test]
fn node_val_orders_strategy_partial_mode_and_operation_before_parent_and_flags() {
    let keys_of = |node: &super::TNode| {
        let opts = pgarbor_sql::ir::ExplainOptions::default();
        match node_val(node, &opts) {
            Val::Obj(entries) => entries.into_iter().map(|(k, _)| k).collect::<Vec<_>>(),
            _ => Vec::new(),
        }
    };
    let node = super::TNode {
        label: "Aggregate".into(),
        node_type: "Aggregate".into(),
        extra: vec![("Strategy", super::vstr("Plain")), ("Partial Mode", super::vstr("Simple"))],
        rel: "Subquery",
        heading: Some("SubPlan 1".into()),
        aware: false,
        disabled: false,
        cost: None,
        actual: None,
        props: Vec::new(),
        worker_sorts: Vec::new(),
        children: Vec::new(),
        members: Vec::new(),
    };
    assert_eq!(
        keys_of(&node),
        [
            "Node Type",
            "Strategy",
            "Partial Mode",
            "Parent Relationship",
            "Subplan Name",
            "Parallel Aware",
            "Async Capable",
            "Disabled",
        ]
    );

    let setop = super::TNode {
        label: "SetOp".into(),
        node_type: "SetOp".into(),
        extra: vec![("Strategy", super::vstr("Sorted")), ("Command", super::vstr("Intersect"))],
        rel: "",
        heading: None,
        aware: false,
        disabled: false,
        cost: None,
        actual: None,
        props: Vec::new(),
        worker_sorts: Vec::new(),
        children: Vec::new(),
        members: Vec::new(),
    };
    assert_eq!(keys_of(&setop), ["Node Type", "Strategy", "Parallel Aware", "Async Capable", "Command", "Disabled"]);

    let modify = super::TNode {
        label: "Update".into(),
        node_type: "ModifyTable".into(),
        extra: vec![("Operation", super::vstr("Update")), ("Relation Name", super::vstr("t"))],
        rel: "",
        heading: None,
        aware: false,
        disabled: false,
        cost: None,
        actual: None,
        props: Vec::new(),
        worker_sorts: Vec::new(),
        children: Vec::new(),
        members: Vec::new(),
    };
    assert_eq!(keys_of(&modify), ["Node Type", "Operation", "Parallel Aware", "Async Capable", "Relation Name", "Disabled"]);
}

pub(super) fn subplan_ref(plan_id: u32) -> pgarbor_sql::ir::BoundExpr {
    use pgarbor_sql::ir::{ExprKind, SubLinkKind, SubPlanRef};
    use pgarbor_types::TypeId;
    pgarbor_sql::ir::BoundExpr::new(
        ExprKind::SubPlan(Box::new(SubPlanRef {
            plan_id,
            kind: SubLinkKind::Scalar,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
        })),
        TypeId::INT4,
    )
}

pub(super) fn subplan_def(id: u32, plan_num: u32, plan: crate::plan::PlanNode) -> crate::plan::SubPlanDef {
    crate::plan::SubPlanDef {
        id,
        plan_num,
        kind: pgarbor_sql::ir::SubLinkKind::Scalar,
        plan,
        n_params: 1,
        is_initplan: false,
        volatility: pgarbor_types::catalog_data::Volatility::Immutable,
    }
}

pub(super) fn plain_node(kind: crate::plan::NodeKind) -> crate::plan::PlanNode {
    crate::plan::PlanNode::new(kind, Vec::new())
}

pub(super) fn result_leaf() -> crate::plan::PlanNode {
    plain_node(crate::plan::NodeKind::Result(crate::plan::ResultNode {
        exprs: Vec::new(),
        one_time_filter: None,
        unscanned: Vec::new(),
    }))
}

pub(super) fn table_ref(oid: u32, name: &str, alias: &str) -> crate::plan::TableRef {
    crate::plan::TableRef {
        oid,
        schema: "public".into(),
        name: name.into(),
        alias: alias.into(),
        ncols: 0,
        col_types: Vec::new(),
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    }
}

pub(super) fn target_meta(oid: u32, name: &str, kind: pgarbor_catalog::model::RelKind) -> pgarbor_sql::ir::TargetTable {
    pgarbor_sql::ir::TargetTable {
        oid,
        namespace: 2200,
        schema: "public".into(),
        name: name.into(),
        kind,
        columns: Vec::new(),
        checks: Vec::new(),
        wco: Vec::new(),
        check_as: None,
        requires: Vec::new(),
    }
}

pub(super) fn plan_of(root: crate::plan::PlanNode, subplans: Vec<crate::plan::SubPlanDef>) -> crate::plan::Plan {
    crate::plan::Plan {
        kind: crate::plan::PlanKind::Select,
        root,
        subplans,
        ctes: Vec::new(),
        output: Vec::new(),
        param_types: Vec::new(),
        view_access: Vec::new(),
        depends_on_role: false,
        deps: pgarbor_catalog::invalidation::PlanDeps::default(),
        unscanned: Vec::new(),
        partitioned: Vec::new(),
        catalog_version: pgarbor_catalog::persist::CatalogVersion::default(),
    }
}

pub(super) fn text_opts() -> super::ExplainOptions {
    super::ExplainOptions { costs: false, ..super::ExplainOptions::default() }
}

#[test]
fn merge_on_subplan_moves_to_input_and_action_qual_precedes_targetlist() {
    use crate::plan::{
        HashJoinNode, JoinType, MergePlanAction, MergePlanActionKind, MergeSpec, ModifyOp, ModifyTableNode,
        ModifyTarget, NodeKind, SeqScan, UpdateSpec,
    };
    use pgarbor_catalog::model::RelKind;
    use pgarbor_sql::ir::MergeMatchKind;

    let table = table_ref(100, "tgt", "t");
    let src = table_ref(101, "src", "s");
    let outer = plain_node(NodeKind::SeqScan(SeqScan {
        table: table.clone(),
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let inner = plain_node(NodeKind::SeqScan(SeqScan {
        table: src,
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let hj = plain_node(NodeKind::HashJoin(Box::new(HashJoinNode {
        join_type: JoinType::Inner,
        inner_unique: false,
        outer,
        inner,
        outer_keys: Vec::new(),
        inner_keys: Vec::new(),
        eq_ops: Vec::new(),
        qual: Some(subplan_ref(0)),
        parallel: false,
    })));
    let target = ModifyTarget {
        table,
        rt: 1,
        members: Vec::new(),
        meta: target_meta(100, "tgt", RelKind::Table),
        checks: Vec::new(),
        wco: Vec::new(),
    };
    let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
        op: ModifyOp::Merge,
        target,
        input: hj,
        rowid_slot: Some(0),
        insert: None,
        update: None,
        returning: Vec::new(),
        returning_extra_from: None,
        target_system: Vec::new(),
        returning_system: Vec::new(),
        returning_versions: false,
        returning_routed_system: false,
        returning_routed_old_system: false,
        merge: Some(MergeSpec {
            source_marker_slot: 1,
            target_slots: Vec::new(),
            on_condition: Some(subplan_ref(0)),
            actions: vec![MergePlanAction {
                match_kind: MergeMatchKind::Matched,
                condition: Some(subplan_ref(3)),
                kind: MergePlanActionKind::Update(UpdateSpec {
                    assignments: vec![(1, subplan_ref(2))],
                    generated: Vec::new(),
                    carried: Vec::new(),
                }),
            }],
        }),
    })));
    let plan = plan_of(
        mt,
        vec![
            subplan_def(0, 0, result_leaf()),
            subplan_def(1, 1, result_leaf()),
            subplan_def(2, 2, result_leaf()),
            subplan_def(3, 3, result_leaf()),
        ],
    );
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    let p_hj = text.find("->  Hash Join").expect("Hash Join");
    let p_s1 = text.find("        SubPlan 1").expect("SubPlan 1 under Hash Join");
    let p_s4 = text.find("  SubPlan 4").expect("SubPlan 4 under Merge");
    let p_s3 = text.find("  SubPlan 3").expect("SubPlan 3 under Merge");
    assert!(p_hj < p_s1 && p_s1 < p_s4 && p_s4 < p_s3, "unexpected order:\n{text}");
}

#[test]
fn hidden_project_over_aggregate_orders_targetlist_subplan_first() {
    use crate::plan::{AggCall, AggSplit, AggStrategy, AggregateNode, NodeKind, ProjectNode};
    use pgarbor_types::TypeId;

    let agg = plain_node(NodeKind::Aggregate(Box::new(AggregateNode {
        strategy: AggStrategy::Plain,
        input: result_leaf(),
        group_keys: Vec::new(),
        aggs: vec![AggCall {
            agg: 2116,
            name: "max".into(),
            args: vec![subplan_ref(0)],
            direct_args: Vec::new(),
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            result_type: TypeId::INT4,
            arg_types: vec![TypeId::INT4],
        }],
        grouping_sets: None,
        expected_groups: Vec::new(),
        having: None,
        split: AggSplit::Simple,
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
    })));
    let proj = plain_node(NodeKind::Project(Box::new(ProjectNode::new(agg, vec![subplan_ref(1)]))));
    let plan = plan_of(proj, vec![subplan_def(0, 0, result_leaf()), subplan_def(1, 1, result_leaf())]);
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    let p_s2 = text.find("  SubPlan 2").expect("SubPlan 2");
    let p_s1 = text.find("  SubPlan 1").expect("SubPlan 1");
    assert!(p_s2 < p_s1, "expected SubPlan 2 before SubPlan 1:\n{text}");
}

#[test]
fn merge_pruned_target_not_kept_by_source_scan_of_same_oid() {
    use crate::plan::{
        AppendNode, ChangedMember, JoinType, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NestedLoopNode,
        NodeKind, SeqScan,
    };
    use pgarbor_catalog::model::RelKind;

    let part2_src = plain_node(NodeKind::SeqScan(SeqScan {
        table: table_ref(202, "part_abc_2", "pt2"),
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let pruned_target = plain_node(NodeKind::Append(AppendNode {
        children: Vec::new(),
        merge: Vec::new(),
        rels: Vec::new(),
        prune: None,
        removed: 2,
        partitionwise: false,
    }));
    let join = plain_node(NodeKind::NestedLoop(Box::new(NestedLoopNode {
        join_type: JoinType::Left,
        inner_unique: false,
        outer: part2_src,
        inner: pruned_target,
        qual: None,
        inner_params: Vec::new(),
    })));
    let target = ModifyTarget {
        table: table_ref(200, "part_abc", "pt"),
        rt: 1,
        members: vec![ChangedMember { rt: 4, table: table_ref(202, "part_abc_2", "pt") }],
        meta: target_meta(200, "part_abc", RelKind::PartitionedTable),
        checks: Vec::new(),
        wco: Vec::new(),
    };
    let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
        op: ModifyOp::Merge,
        target,
        input: join,
        rowid_slot: Some(0),
        insert: None,
        update: None,
        returning: Vec::new(),
        returning_extra_from: None,
        target_system: Vec::new(),
        returning_system: Vec::new(),
        returning_versions: false,
        returning_routed_system: false,
        returning_routed_old_system: false,
        merge: Some(MergeSpec { source_marker_slot: 1, target_slots: Vec::new(), on_condition: None, actions: Vec::new() }),
    })));
    let plan = plan_of(mt, Vec::new());
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    assert!(!text.contains("Merge on part_abc_2"), "unexpected Merge on part_abc_2:\n{text}");
}

#[test]
fn append_gather_keeps_initplans_on_each_gather() {
    use crate::plan::{AppendNode, GatherNode, NodeKind, SeqScan, SortNode};

    let make_branch = |id: u32, alias: &str| {
        let mut scan = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(300, "tenk1", alias),
            filter: Some(subplan_ref(id)),
            with_rowid: false,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        scan.props.push(crate::plan::Prop {
            key: "Filter".into(),
            value: crate::plan::PropValue::Text(format!("(fivethous = (InitPlan {}).col1)", id + 1)),
        });
        let mut g = plain_node(NodeKind::Gather(Box::new(GatherNode {
            input: scan,
            workers: 4,
            single_copy: false,
            merge: Vec::new(),
            hidden: false,
            serial: Vec::new(),
            append_aware: true,
        })));
        g.props.push(crate::plan::Prop { key: "Workers Planned".into(), value: crate::plan::PropValue::Int(4) });
        g
    };
    let app = plain_node(NodeKind::Append(AppendNode {
        children: vec![make_branch(0, "tenk1"), make_branch(1, "tenk1_1")],
        merge: Vec::new(),
        rels: Vec::new(),
        prune: None,
        removed: 0,
        partitionwise: false,
    }));
    let sort = plain_node(NodeKind::Sort(Box::new(SortNode { input: app, keys: Vec::new(), limit: None, presorted: 0 })));
    let mut init1 = subplan_def(0, 0, result_leaf());
    init1.n_params = 0;
    init1.is_initplan = true;
    let mut init2 = subplan_def(1, 1, result_leaf());
    init2.n_params = 0;
    init2.is_initplan = true;
    let plan = plan_of(sort, vec![init1, init2]);
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    let p_app = text.find("->  Append").expect("Append");
    let p_g1 = text.find("->  Gather").expect("first Gather");
    let p_i1 = text.find("InitPlan 1").expect("InitPlan 1");
    let p_i2 = text.find("InitPlan 2").expect("InitPlan 2");
    assert!(p_app < p_g1 && p_g1 < p_i1 && p_i1 < p_i2, "unexpected InitPlan placement:\n{text}");
    assert!(text.contains("              InitPlan 1"), "expected InitPlan 1 indented under Gather:\n{text}");
    assert!(text.contains("              InitPlan 2"), "expected InitPlan 2 indented under Gather:\n{text}");
}

#[test]
fn worker_sorts_render_in_text_and_json_and_skip_in_progress() {
    use super::{ActualStats, NodeActual, ScanCounters, SortMethod, SortReport, Space, TriggerReport};
    use crate::plan::{NodeKind, SortNode};
    use pgarbor_sql::ir::ExplainFormat;

    let scan = plain_node(NodeKind::SeqScan(crate::plan::SeqScan {
        table: table_ref(10, "tenk1", "tenk1"),
        filter: None,
        with_rowid: false,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let sort = plain_node(NodeKind::Sort(Box::new(SortNode { input: scan, keys: Vec::new(), limit: None, presorted: 0 })));
    let plan = plan_of(sort, Vec::new());
    let rep = |method, kilobytes| SortReport { method, space: Space { disk: false, kilobytes } };
    let actual = ActualStats {
        nodes: vec![
            NodeActual {
                rows: 2000.0,
                loops: 1,
                scan: ScanCounters {
                    sort: Some(rep(SortMethod::Quicksort, 128)),
                    worker_sorts: vec![
                        (0, rep(SortMethod::Quicksort, 120)),
                        (1, rep(SortMethod::InProgress, 0)),
                        (2, rep(SortMethod::Quicksort, 124)),
                    ],
                    ..ScanCounters::default()
                },
                ..NodeActual::default()
            },
            NodeActual { rows: 2000.0, loops: 1, ..NodeActual::default() },
        ],
        triggers: TriggerReport::default(),
        execution_ms: 1.0,
        serialization: None,
    };
    let text_opts = super::ExplainOptions { analyze: true, timing: false, costs: false, ..super::ExplainOptions::default() };
    let text = super::render_analyze(&plan, &text_opts, &super::ExplainSession::default(), &actual).expect("text").join("\n");
    assert!(text.contains("  Sort Method: quicksort  Memory: 128kB\n"), "{text}");
    assert!(text.contains("  Worker 0:  Sort Method: quicksort  Memory: 120kB\n"), "{text}");
    assert!(!text.contains("Worker 1:"), "{text}");
    assert!(text.contains("  Worker 2:  Sort Method: quicksort  Memory: 124kB\n"), "{text}");

    let json_opts = super::ExplainOptions { format: ExplainFormat::Json, ..text_opts };
    let json = super::render_analyze(&plan, &json_opts, &super::ExplainSession::default(), &actual).expect("json").join("\n");
    assert!(json.contains("\"Workers\": ["), "{json}");
    assert!(json.contains("\"Worker Number\": 0"), "{json}");
    assert!(!json.contains("\"Worker Number\": 1"), "{json}");
    assert!(json.contains("\"Worker Number\": 2"), "{json}");
}
