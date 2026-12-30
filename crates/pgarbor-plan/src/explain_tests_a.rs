//! Unit tests (part A) and shared test fixtures for EXPLAIN annotation and labels.

use super::ann_shown_mod::ann_shown;
use super::dml_output::{dml_merge_output, whole_row_scan_output};
use super::expr::encloses_whole;
use super::output::reorder_hash_scan_output;
use super::props::{prop_list, HiddenScan, Pending};
use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::plan::{
    AggSplit, AggStrategy, AggregateNode, CteScan, DistinctNode, DistinctStrategy, FilterNode, HashJoinNode,
    IndexBounds, IndexRef, IndexScan, InsertSpec, JoinType, MergePlanActionKind, ModifyOp, NestedLoopNode, Prop,
    PropValue, ResultNode, ScanDirection, SeqScan, SetOpCmd, SetOpNode, TableRef, ValuesScan,
};
use pgarbor_types::TypeId;

pub(super) fn tref(name: &str, alias: &str) -> TableRef {
    TableRef {
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
        oid: 16384,
        schema: "public".to_string(),
        name: name.to_string(),
        alias: alias.to_string(),
        ncols: 1,
        col_types: vec![TypeId::BOOL],
    }
}

pub(super) fn seq(name: &str, alias: &str) -> PlanNode {
    let scan = SeqScan { table: tref(name, alias), filter: None, with_rowid: false, system: Vec::new(), needed: vec![true], sample: None, tid: None };
    PlanNode::new(NodeKind::SeqScan(scan), Vec::new())
}

pub(super) fn index_scan(direction: ScanDirection) -> PlanNode {
    let index = IndexRef {
        oid: 16385,
        name: "t_pkey".to_string(),
        unique: true,
        primary: true,
        nulls_not_distinct: false,
        keys: Vec::new(),
    };
    let scan = IndexScan {
        table: tref("t", "t"),
        index,
        bounds: IndexBounds::default(),
        index_cond: Vec::new(),
        tested: Vec::new(),
        recheck_index_cond: false,
        filter: None,
        direction,
        with_rowid: false, system: Vec::new(),
        needed: vec![true],
        method: None,
        index_only: None,
    };
    PlanNode::new(NodeKind::IndexScan(scan), Vec::new())
}

pub(super) fn hash_join(join_type: JoinType) -> PlanNode {
    let join = HashJoinNode {
        inner_unique: false,
        join_type,
        outer: seq("u", "u"),
        inner: seq("t", "t"),
        outer_keys: Vec::new(),
        inner_keys: Vec::new(),
        eq_ops: Vec::new(),
        qual: None,
        parallel: false,
    };
    PlanNode::new(NodeKind::HashJoin(Box::new(join)), Vec::new())
}

pub(super) fn nested_loop(join_type: JoinType) -> PlanNode {
    let join = NestedLoopNode {
        inner_unique: false,
        join_type,
        outer: seq("u", "u"),
        inner: seq("t", "t"),
        qual: None,
        inner_params: Vec::new(),
    };
    PlanNode::new(NodeKind::NestedLoop(Box::new(join)), Vec::new())
}

pub(super) fn aggregate(strategy: AggStrategy) -> PlanNode {
    let agg = AggregateNode {
        split: Default::default(),
        strategy,
        input: seq("t", "t"),
        group_keys: Vec::new(),
        aggs: Vec::new(),
        grouping_sets: None,
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
        expected_groups: vec![1.0],
        having: None,
    };
    PlanNode::new(NodeKind::Aggregate(Box::new(agg)), Vec::new())
}

pub(super) fn distinct(strategy: DistinctStrategy) -> PlanNode {
    let node = DistinctNode { strategy, input: seq("t", "t"), key_slots: vec![0], collations: vec![0] };
    PlanNode::new(NodeKind::Distinct(Box::new(node)), Vec::new())
}

#[test]
fn scan_labels_follow_pg_format() {
    assert_eq!(node_label(&seq("t", "t"), false).unwrap(), "Seq Scan on t");
    assert_eq!(node_label(&seq("t", "x"), false).unwrap(), "Seq Scan on t x");
    assert_eq!(node_label(&seq("t", "t"), true).unwrap(), "Seq Scan on public.t");
    assert_eq!(node_label(&seq("Weird Name", "Weird Name"), false).unwrap(), "Seq Scan on \"Weird Name\"");
    let values = PlanNode::new(NodeKind::ValuesScan(ValuesScan::new(Vec::new(), None)), Vec::new());
    assert_eq!(node_label(&values, false).unwrap(), "Values Scan on \"*VALUES*\"");
}

#[test]
fn index_scan_labels_follow_direction() {
    let forward = index_scan(ScanDirection::Forward);
    assert_eq!(node_label(&forward, false).unwrap(), "Index Scan using t_pkey on t");
    let backward = index_scan(ScanDirection::Backward);
    assert_eq!(node_label(&backward, false).unwrap(), "Index Scan Backward using t_pkey on t");
}

#[test]
fn join_labels_omit_inner_word() {
    assert_eq!(node_label(&hash_join(JoinType::Inner), false).unwrap(), "Hash Join");
    assert_eq!(node_label(&hash_join(JoinType::Left), false).unwrap(), "Hash Left Join");
    assert_eq!(node_label(&hash_join(JoinType::Full), false).unwrap(), "Hash Full Join");
    assert_eq!(node_label(&hash_join(JoinType::RightSemi), false).unwrap(), "Hash Right Semi Join");
    assert_eq!(node_label(&hash_join(JoinType::RightAnti), false).unwrap(), "Hash Right Anti Join");
    assert_eq!(node_label(&nested_loop(JoinType::Inner), false).unwrap(), "Nested Loop");
    assert_eq!(node_label(&nested_loop(JoinType::Left), false).unwrap(), "Nested Loop Left Join");
    assert_eq!(node_label(&nested_loop(JoinType::Anti), false).unwrap(), "Nested Loop Anti Join");
}

#[test]
fn aggregate_and_distinct_labels() {
    assert_eq!(node_label(&aggregate(AggStrategy::Plain), false).unwrap(), "Aggregate");
    assert_eq!(node_label(&aggregate(AggStrategy::Hashed), false).unwrap(), "HashAggregate");
    assert_eq!(node_label(&aggregate(AggStrategy::Sorted), false).unwrap(), "GroupAggregate");
    assert_eq!(node_label(&distinct(DistinctStrategy::Hashed), false).unwrap(), "HashAggregate");
    assert_eq!(node_label(&distinct(DistinctStrategy::Sorted), false).unwrap(), "Unique");
}

#[test]
fn key_text_adds_parentheses_only_when_the_text_is_not_already_one_group() {
    assert!(encloses_whole("(g % 1000)"));
    assert!(encloses_whole("((a) + (b))"));
    assert!(encloses_whole("(')' || x)"));
    assert!(!encloses_whole("(a) + (b)"));
    assert!(!encloses_whole("distinct_func(1)"));
    assert!(!encloses_whole("(a"));
}

#[test]
fn set_op_and_result_labels() {
    let set_op = SetOpNode { cmd: SetOpCmd::IntersectAll, sorted: false, left: seq("t", "t"), right: seq("u", "u"), collations: vec![0] };
    let node = PlanNode::new(NodeKind::SetOp(Box::new(set_op)), Vec::new());
    assert_eq!(node_label(&node, false).unwrap(), "HashSetOp Intersect All");
    let result = ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() };
    let node = PlanNode::new(NodeKind::Result(result), Vec::new());
    assert_eq!(node_label(&node, false).unwrap(), "Result");
}

#[test]
fn filter_label_is_the_child_label() {
    let filter = FilterNode { input: seq("t", "t"), predicate: BoundExpr::bool_const(true), gate: false };
    let node = PlanNode::new(NodeKind::Filter(Box::new(filter)), Vec::new());
    assert_eq!(node_label(&node, false).unwrap(), "Seq Scan on t");
}

#[test]
fn cte_and_worktable_scan_labels_avoid_unimplemented() {
    let cte_bare = PlanNode::new(NodeKind::CteScan(CteScan { cte_id: 0, alias: String::new(), filter: None }), Vec::new());
    assert_eq!(node_label(&cte_bare, false).unwrap(), "CTE Scan");

    let cte_alias = PlanNode::new(NodeKind::CteScan(CteScan { cte_id: 0, alias: "r".into(), filter: None }), Vec::new());
    assert_eq!(node_label(&cte_alias, false).unwrap(), "CTE Scan on r");

    let cte_quoted = PlanNode::new(NodeKind::CteScan(CteScan { cte_id: 1, alias: "My CTE".into(), filter: None }), Vec::new());
    assert_eq!(node_label(&cte_quoted, false).unwrap(), "CTE Scan on \"My CTE\"");

    let wt_bare = PlanNode::new(
        NodeKind::WorkTableScan(crate::plan::WorkTableScan { cte_id: 0, alias: String::new(), filter: None }),
        Vec::new(),
    );
    assert_eq!(node_label(&wt_bare, false).unwrap(), "WorkTable Scan");

    let wt_alias = PlanNode::new(
        NodeKind::WorkTableScan(crate::plan::WorkTableScan { cte_id: 0, alias: "rec".into(), filter: None }),
        Vec::new(),
    );
    assert_eq!(node_label(&wt_alias, false).unwrap(), "WorkTable Scan on rec");
}

#[test]
fn annotate_constant_scan_filter() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let options = PlanOptions { for_explain: true, ..PlanOptions::default() };
    let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() };
    let mut st = PlannerState::new(&ctx);
    st.enter_level(vec![("t".to_string(), vec!["a".to_string()])]);
    let mut node = seq("t", "t");
    if let NodeKind::SeqScan(scan) = &mut node.kind {
        scan.filter = Some(BoundExpr::bool_const(false));
    }
    annotate_plan(&mut st, &mut node).expect("annotate");
    assert_eq!(node.props.len(), 1);
    assert_eq!(node.props[0].key, "Filter");
    assert_eq!(node.props[0].value, PropValue::Text("false".to_string()));
}

#[test]
fn annotate_preserves_full_part_agg_prop() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options: PlanOptions { for_explain: true, ..PlanOptions::default() }, rows_written: None, notices: Default::default(), functions: Default::default() };
    let mut st = PlannerState::new(&ctx);
    st.enter_level(vec![("t".to_string(), vec!["a".to_string()])]);
    let mut node = seq("t", "t");
    let spec = crate::parallel::DeferredGatherSpec { workers: 2, single_copy: false, is_merge: false, hidden: false, serial: vec![1], append_aware: true, est: crate::plan::Estimate::default(), split_agg: None };
    node.hints = crate::parallel::PlanHints { deferred_gather: Some(Box::new(spec.clone())), planner_handled: true, full_part_agg: true };
    annotate_plan(&mut st, &mut node).expect("annotate");
    assert!(node.hints.full_part_agg && node.hints.planner_handled);
    assert_eq!(node.hints.deferred_gather.as_deref(), Some(&spec));
    assert!(!node.props.iter().any(|p| p.key.starts_with("__pgarbor_")));
}

#[test]
fn explain_parallel_hash_and_workers_planned_text() {
    let mut join = hash_join(JoinType::RightSemi);
    if let NodeKind::HashJoin(h) = &mut join.kind {
        h.parallel = true;
    }
    let mut gather = PlanNode::new(
        NodeKind::Gather(Box::new(crate::plan::GatherNode {
            input: join,
            workers: 2,
            single_copy: false,
            merge: Vec::new(),
            hidden: false,
            serial: Vec::new(),
            append_aware: false,
        })),
        Vec::new(),
    );
    gather.props.push(Prop { key: "Workers Planned".to_string(), value: PropValue::Int(2) });
    let plan = crate::plan::Plan {
        kind: crate::plan::PlanKind::Select,
        root: gather,
        subplans: Vec::new(),
        ctes: Vec::new(),
        output: Vec::new(),
        param_types: Vec::new(),
        view_access: Vec::new(),
        depends_on_role: false,
        deps: Default::default(),
        unscanned: Vec::new(),
        partitioned: Vec::new(),
        catalog_version: pgarbor_catalog::CatalogVersion::default(),
    };
    let opts = pgarbor_sql::ir::ExplainOptions { costs: false, ..Default::default() };
    let lines = crate::explain_fmt::render(&plan, &opts, &crate::explain_fmt::ExplainSession::default()).expect("render");
    assert!(lines.iter().any(|l| l == "  Workers Planned: 2"), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("Parallel Hash Right Semi Join")), "{lines:?}");
    assert!(lines.iter().any(|l| l.contains("->  Parallel Hash")), "{lines:?}");
}

#[test]
fn reorder_hash_scan_output_places_tableoid_in_target_order() {
    let col = |attnum: i16, ty: TypeId| BoundExpr::column(0, 1, attnum, ty);
    let mut scan = seq("hjtest_1", "hjtest_1");
    scan.vars = vec![col(1, TypeId::TEXT), col(2, TypeId::INT4), col(3, TypeId::INT4), col(4, TypeId::BOOL)];
    scan.props.push(prop_list(
        "Output",
        vec![
            "hjtest_1.a".into(),
            "hjtest_1.b".into(),
            "hjtest_1.id".into(),
            "hjtest_1.tableoid".into(),
        ],
    ));
    let mut proj = PlanNode::new(
        NodeKind::Project(Box::new(ProjectNode::new(scan, vec![col(1, TypeId::TEXT), col(2, TypeId::INT4), col(3, TypeId::INT4), col(-6, TypeId::OID)]))),
        Vec::new(),
    );
    proj.vars = vec![col(1, TypeId::TEXT), col(2, TypeId::INT4), col(3, TypeId::INT4), col(-6, TypeId::OID)];
    let parent_vars = vec![col(1, TypeId::TEXT), col(-6, TypeId::OID)];
    let outer_keys = vec![col(3, TypeId::INT4), col(2, TypeId::INT4)];
    let inner_keys = vec![BoundExpr::column(0, 2, 2, TypeId::INT4), BoundExpr::column(0, 2, 4, TypeId::INT4)];
    let reordered = reorder_hash_scan_output(&mut proj, &parent_vars, &outer_keys, &inner_keys, None).expect("reordered");
    assert_eq!(reordered, vec!["hjtest_1.a", "hjtest_1.tableoid", "hjtest_1.id", "hjtest_1.b"]);
}

#[test]
fn finalize_hash_agg_strips_partial_before_note_terms() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let options = PlanOptions { for_explain: true, verbose: true, ..PlanOptions::default() };
    let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() };
    let mut st = PlannerState::new(&ctx);
    st.enter_level(vec![("pagg_test".to_string(), vec!["y".to_string(), "x".to_string()])]);
    st.enter_level(vec![("a1".to_string(), vec!["y".to_string(), "t".to_string()])]);
    let y = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let x = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let agg = BoundExpr::new(
        ExprKind::Aggref(Box::new(pgarbor_sql::ir::Aggref {
            agg: 3538,
            name: "string_agg".to_string(),
            args: vec![x],
            direct_args: Vec::new(),
            kind: pgarbor_types::catalog_data::AggKind::Normal,
            distinct: false,
            filter: None,
            order_by: Vec::new(),
            star: false,
            variadic: false,
            levels_up: 0,
        })),
        TypeId::TEXT,
    );
    let call = AggCall {
        agg: 3538,
        name: "string_agg".to_string(),
        args: Vec::new(),
        direct_args: Vec::new(),
        distinct: false,
        filter: None,
        order_by: Vec::new(),
        star: false,
        result_type: TypeId::TEXT,
        arg_types: vec![TypeId::TEXT],
    };
    let mut partial = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            input: seq("pagg_test", "pagg_test"),
            strategy: AggStrategy::Hashed,
            split: AggSplit::Partial,
            group_keys: vec![y.clone()],
            aggs: vec![call.clone()],
            having: None,
            grouping_sets: None,
            expected_groups: Vec::new(),
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        })),
        Vec::new(),
    );
    partial.vars = vec![y.clone(), agg.clone()];
    let mut final_agg = PlanNode::new(
        NodeKind::Aggregate(Box::new(AggregateNode {
            input: partial,
            strategy: AggStrategy::Hashed,
            split: AggSplit::Final,
            group_keys: vec![y.clone()],
            aggs: vec![call],
            having: None,
            grouping_sets: None,
            expected_groups: Vec::new(),
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        })),
        Vec::new(),
    );
    final_agg.vars = vec![y.clone(), agg.clone()];
    let mut pend = Pending::default();
    pend.scans.push(HiddenScan {
        level: 1,
        rt_index: 1,
        merged: true,
        vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT4), BoundExpr::column(0, 1, 2, TypeId::TEXT)],
        exprs: vec![y, agg],
        within: 0,
    });
    let mut outer = Vec::new();
    let given = ann_shown(&mut st, &mut final_agg, pend, &mut outer, &mut []).expect("ann_shown");
    let term = st.scan_terms.get(&(1, 1)).and_then(|v| v.get(1)).and_then(|o| o.as_ref()).expect("recorded term");
    assert!(!term.bare.contains("PARTIAL"), "term leaked PARTIAL: {term:?}");
    assert!(!term.qualified.contains("PARTIAL"), "term leaked PARTIAL: {term:?}");
    assert!(given.out.iter().all(|k| !k.bare.contains("PARTIAL")), "out leaked PARTIAL");
}

#[test]
fn dummy_result_over_inlined_cte_uses_materialized_cte_name() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let options = PlanOptions { for_explain: true, verbose: true, ..PlanOptions::default() };
    let ctx = PlanContext { env: &env, param_types: Vec::new(), param_values: None, options, rows_written: None, notices: Default::default(), functions: Default::default() };
    let mut st = PlannerState::new(&ctx);
    st.range_names = vec![
        vec![],
        vec![("t".to_string(), vec!["c".to_string()])],
        vec![("cte".to_string(), vec!["c".to_string()])],
    ];
    st.ctes.push(crate::plan::CteDef {
        id: 0,
        name: "cte".to_string(),
        columns: vec![crate::plan::OutCol { name: "c".to_string(), ty: TypeId::RECORD }],
        body: CteBodyPlan::Query(PlanNode::new(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), Vec::new())),
        materialize: true,
    });
    let mut node = PlanNode::new(
        NodeKind::Result(ResultNode {
            exprs: vec![BoundExpr::null(TypeId::RECORD)],
            one_time_filter: Some(BoundExpr::bool_const(false)),
            unscanned: Vec::new(),
        }),
        Vec::new(),
    );
    node.level = 1;
    node.vars = vec![BoundExpr::column(0, 1, 1, TypeId::RECORD)];
    let mut pend = Pending::default();
    pend.output = Some((vec![BoundExpr::column(0, 1, 1, TypeId::RECORD)], 1));
    let mut outer = Vec::new();
    ann_shown(&mut st, &mut node, pend, &mut outer, &mut []).expect("ann_shown");
    let out_prop = node.props.iter().find(|p| p.key == "Output").expect("Output");
    assert_eq!(out_prop.value, PropValue::List(vec!["cte.c".to_string()]));
}

#[test]
fn whole_row_scan_output_prints_star_only_when_no_attr_needed() {
    let mut scan = seq("int8_tbl", "int8_tbl");
    scan.vars = vec![
        BoundExpr::column(0, 1, 1, TypeId::INT8),
        BoundExpr::column(0, 1, 2, TypeId::INT8),
    ];
    let whole = BoundExpr::column(0, 1, 0, TypeId::RECORD);
    let q2 = BoundExpr::column(0, 1, 2, TypeId::INT8);
    assert!(whole_row_scan_output(&scan, &[&whole]).is_some());
    assert!(whole_row_scan_output(&scan, &[&whole, &q2]).is_none());
}

#[test]
fn dml_merge_output_prunes_target_data_col_and_orders_empty_partitioned_target() {
    use crate::plan::{MergePlanAction, MergeSpec, ModifyTableNode, ModifyTarget};
    let t_ctid = BoundExpr::column(0, 1, crate::planner::ROWID_ATTNUM, TypeId::TID);
    let t_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let t_c = BoundExpr::column(0, 1, 3, TypeId::INT4);
    let s_a = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let s_ctid = BoundExpr::column(0, 2, crate::planner::ROWID_ATTNUM, TypeId::TID);
    let mut input = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
    input.vars = vec![t_ctid.clone(), t_a.clone(), t_c.clone(), s_a.clone(), s_ctid.clone()];
    let cond = BoundExpr::new(ExprKind::InputRef(2), TypeId::INT4); // t.c
    let on = BoundExpr::new(ExprKind::InputRef(1), TypeId::INT4); // t.a
    let mut meta = pgarbor_sql::ir::TargetTable {
        oid: 100,
        namespace: 2200,
        schema: "public".into(),
        name: "tgt".into(),
        kind: pgarbor_catalog::model::RelKind::Table,
        columns: Vec::new(),
        checks: Vec::new(),
        wco: Vec::new(),
        check_as: None,
        requires: Vec::new(),
    };
    let spec = MergeSpec {
        source_marker_slot: 4,
        target_slots: vec![Some(1), None, Some(2)],
        on_condition: Some(on),
        actions: vec![MergePlanAction {
            match_kind: pgarbor_sql::ir::MergeMatchKind::Matched,
            condition: Some(cond),
            kind: MergePlanActionKind::DoNothing,
        }],
    };
    let mut m = ModifyTableNode {
        op: ModifyOp::Merge,
        target: ModifyTarget {
            table: tref("tgt", "t"),
            rt: 1,
            members: Vec::new(),
            meta: meta.clone(),
            checks: Vec::new(),
            wco: Vec::new(),
        },
        input: input.clone(),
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
        merge: Some(spec.clone()),
    };
    let (out, _, part) = dml_merge_output(&m).expect("non-partitioned");
    assert!(!part);
    assert_eq!(out, vec![t_ctid.clone(), s_ctid.clone()]);
    assert!(!out.contains(&t_c));

    meta.kind = pgarbor_catalog::model::RelKind::PartitionedTable;
    m.target.meta = meta;
    m.input = input;
    m.merge = Some(MergeSpec {
        actions: vec![MergePlanAction {
            match_kind: pgarbor_sql::ir::MergeMatchKind::NotMatchedByTarget,
            condition: None,
            kind: MergePlanActionKind::Insert {
                values: vec![BoundExpr::new(ExprKind::InputRef(3), TypeId::INT4)],
                spec: InsertSpec {
                    columns: vec![1],
                    defaults: Vec::new(),
                    supplied_checks: Vec::new(),
                    generated: Vec::new(),
                    on_conflict: None,
                },
            },
        }],
        ..spec
    });
    let (out_p, _, part_p) = dml_merge_output(&m).expect("partition-less partitioned");
    assert!(part_p);
    assert_eq!(out_p, vec![s_a, s_ctid, t_ctid]);
}

pub(super) fn render_explain(env: &pgarbor_catalog::CatalogEnv, sql: &str, verbose: bool, extra_opts: impl FnOnce(&mut crate::context::PlanOptions)) -> String {
    let raw = pgarbor_sql::parse_one(sql).expect("parse");
    let bctx = pgarbor_sql::BindContext {
        env,
        session: pgarbor_sql::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
    let mut opts = crate::context::PlanOptions { for_explain: true, verbose, ..crate::context::PlanOptions::default() };
    extra_opts(&mut opts);
    let pctx = crate::context::PlanContext {
        env,
        param_types: bound.param_types.clone(),
        param_values: None,
        options: opts,
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let plan = crate::plan(&bound.statement, &pctx).expect("plan");
    let sess = crate::explain_fmt::ExplainSession {
        planner: pctx.options.clone(),
        ..Default::default()
    };
    explain_plan(
        &plan,
        &ExplainOptions { verbose, costs: false, ..ExplainOptions::default() },
        &sess,
    )
    .expect("explain")
    .join("\n")
}
