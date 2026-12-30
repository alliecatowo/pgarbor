use super::fmt_render::{json_write, text_node, top_entries, with_removed_by_filter};
use super::*;
use crate::plan::{AggSplit, AggStrategy, NodeKind, PlanKind, SeqScan, TableRef};
use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_catalog::persist::CatalogVersion;
use pgarbor_sql::ir::ExplainSerialize;

fn opts(costs: bool) -> ExplainOptions {
    ExplainOptions { costs, ..ExplainOptions::default() }
}

/// Node in the tree model (no labels from PLN-15 needed).
fn tn(label: &str, props: &[(&str, &str)], children: Vec<TNode>) -> TNode {
    TNode {
        label: label.to_string(),
        node_type: label.to_string(),
        extra: Vec::new(),
        rel: "Outer",
        heading: None,
        cost: None,
        actual: None,
        aware: false,
        disabled: false,
        members: Vec::new(),
        props: props
            .iter()
            .map(|(k, v)| Prop { key: k.to_string(), value: PropValue::Text(v.to_string()) })
            .collect(),
        worker_sorts: Vec::new(),
        children,
    }
}

fn block(mut t: TNode, rel: &'static str, heading: &str) -> TNode {
    t.rel = rel;
    t.heading = Some(heading.to_string());
    t
}

fn text_of(root: &TNode, o: &ExplainOptions) -> String {
    let mut out = Vec::new();
    text_node(&mut out, root, None, o);
    out.join("\n")
}

fn seq_scan_plan() -> Plan {
    let table = TableRef {
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
        oid: 0,
        schema: "public".to_string(),
        name: "t".to_string(),
        alias: "t".to_string(),
        ncols: 0,
        col_types: Vec::new(),
    };
    let mut root = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table, filter: None, with_rowid: false, system: Vec::new(), needed: Vec::new(), sample: None, tid: None }),
        Vec::new(),
    );
    root.props.push(Prop { key: "Filter".to_string(), value: PropValue::Text("(a = 5)".to_string()) });
    Plan {
        kind: PlanKind::Select,
        root,
        subplans: Vec::new(),
        ctes: Vec::new(),
        output: Vec::new(),
        param_types: Vec::new(),
        view_access: Vec::new(),
        depends_on_role: false,
        deps: PlanDeps::default(),
        unscanned: Vec::new(),
        partitioned: Vec::new(),
        catalog_version: CatalogVersion::default(),
    }
}

#[test]
fn serialization_line_rounds_up_to_kilobytes() {
    let o = ExplainOptions { analyze: true, serialize: Some(ExplainSerialize::Text), ..opts(false) };
    let actual = ActualStats {
        nodes: Vec::new(),
        triggers: TriggerReport::default(),
        execution_ms: 0.0,
        serialization: Some(Serialization { bytes: 1025, time_ms: 0.0 }),
    };
    let entries = top_entries(&tn("Result", &[], vec![]), &o, &ExplainSession::default(), Some(&actual));
    let mut json = String::new();
    json_write(&Val::Obj(entries), 0, &mut json);
    assert!(json.contains("\"Output Volume\": 2"), "{json}");
}

#[test]
fn text_hash_join_fixture() {
    let root = tn(
        "Hash Join",
        &[("Hash Cond", "(u.a = t.a)")],
        vec![
            tn("Seq Scan on u", &[], vec![]),
            tn("Hash", &[], vec![tn("Seq Scan on t", &[], vec![])]),
        ],
    );
    let expected = [
        "Hash Join",
        "  Hash Cond: (u.a = t.a)",
        "  ->  Seq Scan on u",
        "  ->  Hash",
        "        ->  Seq Scan on t",
    ]
    .join("\n");
    assert_eq!(text_of(&root, &opts(false)), expected);
}

#[test]
fn text_update_fixture_property_indent() {
    let root = tn(
        "Update on t",
        &[],
        vec![tn(
            "Nested Loop",
            &[],
            vec![
                tn("Seq Scan on u", &[("Filter", "(d = 1)")], vec![]),
                tn("Index Scan using t_pkey on t", &[("Index Cond", "(a = u.a)")], vec![]),
            ],
        )],
    );
    let expected = [
        "Update on t",
        "  ->  Nested Loop",
        "        ->  Seq Scan on u",
        "              Filter: (d = 1)",
        "        ->  Index Scan using t_pkey on t",
        "              Index Cond: (a = u.a)",
    ]
    .join("\n");
    assert_eq!(text_of(&root, &opts(false)), expected);
}

#[test]
fn text_cost_annotation() {
    let mut root = tn("Seq Scan on t", &[], vec![]);
    root.cost = Some(Estimate { startup_cost: 0.0, total_cost: 2.25, rows: 1.0, width: 12 });
    assert_eq!(text_of(&root, &opts(true)), "Seq Scan on t  (cost=0.00..2.25 rows=1 width=12)");
    assert_eq!(text_of(&root, &opts(false)), "Seq Scan on t");
}

#[test]
fn text_initplan_fixture() {
    let limit = tn(
        "Limit",
        &[],
        vec![tn("Index Only Scan Backward using u_a_idx on u", &[("Index Cond", "(a IS NOT NULL)")], vec![])],
    );
    let mut result = tn("Result", &[], vec![]);
    result.children.push(block(limit, "InitPlan", "InitPlan 1"));
    let mut root = tn("Seq Scan on t", &[("Filter", "(a = (InitPlan 2).col1)")], vec![]);
    root.children.push(block(result, "InitPlan", "InitPlan 2"));
    let expected = [
        "Seq Scan on t",
        "  Filter: (a = (InitPlan 2).col1)",
        "  InitPlan 2",
        "    ->  Result",
        "          InitPlan 1",
        "            ->  Limit",
        "                  ->  Index Only Scan Backward using u_a_idx on u",
        "                        Index Cond: (a IS NOT NULL)",
    ]
    .join("\n");
    assert_eq!(text_of(&root, &opts(false)), expected);
}

#[test]
fn text_subplan_fixture() {
    let mut root = tn("Seq Scan on t", &[], vec![]);
    let agg = tn("Aggregate", &[], vec![tn("Bitmap Heap Scan on u", &[], vec![])]);
    root.children.push(block(agg, "SubPlan", "SubPlan 1"));
    let expected = [
        "Seq Scan on t",
        "  SubPlan 1",
        "    ->  Aggregate",
        "          ->  Bitmap Heap Scan on u",
    ]
    .join("\n");
    assert_eq!(text_of(&root, &opts(false)), expected);
}

#[test]
fn text_analyze_never_executed_and_actual() {
    let mut root = tn("Seq Scan on t", &[], vec![]);
    root.actual = Some(NodeActual { rows: 5.0, loops: 1, startup_ms: 0.01, total_ms: 0.02, removed_by_filter: None, scan: ScanCounters::default(), buffers: Default::default() });
    let o = ExplainOptions { timing: true, ..opts(false) };
    assert_eq!(text_of(&root, &o), "Seq Scan on t (actual time=0.010..0.020 rows=5.00 loops=1)");
    root.actual = Some(NodeActual { rows: 0.0, loops: 0, startup_ms: 0.0, total_ms: 0.0, removed_by_filter: None, scan: ScanCounters::default(), buffers: Default::default() });
    assert_eq!(text_of(&root, &opts(false)), "Seq Scan on t (never executed)");
}

#[test]
fn analyze_footer_times_need_summary() {
    let actual = ActualStats {
        serialization: None,
        triggers: TriggerReport::default(),
        nodes: vec![NodeActual { rows: 2.0, loops: 1, startup_ms: 0.0, total_ms: 0.0, removed_by_filter: None, scan: ScanCounters::default(), buffers: Default::default() }],
        execution_ms: 0.2,
    };
    let off = ExplainOptions { analyze: true, summary: false, timing: false, ..opts(false) };
    let lines = render_analyze(&seq_scan_plan(), &off, &ExplainSession::default(), &actual).expect("render");
    assert!(lines.iter().all(|l| !l.starts_with("Execution Time") && !l.starts_with("Planning Time")));
    assert!(lines[0].ends_with("(actual rows=2.00 loops=1)"), "got {:?}", lines[0]);
    let on = ExplainOptions { analyze: true, summary: true, timing: false, ..opts(false) };
    let lines = render_analyze(&seq_scan_plan(), &on, &ExplainSession::default(), &actual).expect("render");
    assert_eq!(lines.last().map(String::as_str), Some("Execution Time: 0.200 ms"));
}

#[test]
fn json_seq_scan_matches_doc_fixture() {
    let o = ExplainOptions { format: ExplainFormat::Json, ..opts(false) };
    let lines = render(&seq_scan_plan(), &o, &ExplainSession::default()).expect("render");
    let expected = [
        "[",
        "  {",
        "    \"Plan\": {",
        "      \"Node Type\": \"Seq Scan\",",
        "      \"Parallel Aware\": false,",
        "      \"Async Capable\": false,",
        "      \"Relation Name\": \"t\",",
        "      \"Alias\": \"t\",",
        "      \"Disabled\": false,",
        "      \"Filter\": \"(a = 5)\"",
        "    }",
        "  }",
        "]",
    ]
    .join("\n");
    assert_eq!(lines.join("\n"), expected);
}

#[test]
fn yaml_seq_scan_matches_doc_fixture() {
    let lines = render(&seq_scan_plan(), &ExplainOptions { format: ExplainFormat::Yaml, ..opts(false) }, &ExplainSession::default())
        .expect("render");
    let expected = [
        "- Plan: ",
        "    Node Type: \"Seq Scan\"",
        "    Parallel Aware: false",
        "    Async Capable: false",
        "    Relation Name: \"t\"",
        "    Alias: \"t\"",
        "    Disabled: false",
        "    Filter: \"(a = 5)\"",
    ]
    .join("\n");
    assert_eq!(lines.join("\n"), expected);
}

#[test]
fn xml_wraps_the_plan_in_a_query_element() {
    let o = ExplainOptions { format: ExplainFormat::Xml, ..opts(false) };
    let lines = render(&seq_scan_plan(), &o, &ExplainSession::default()).expect("xml");
    assert_eq!(lines.get(1).map(String::as_str), Some("  <Query>"));
    assert!(lines.iter().any(|l| l == "      <Node-Type>Seq Scan</Node-Type>"), "{lines:?}");
}

#[test]
fn text_seq_scan_from_plan_uses_node_label() {
    let lines = render(&seq_scan_plan(), &opts(false), &ExplainSession::default()).expect("render");
    assert_eq!(lines, vec!["Seq Scan on t".to_string(), "  Filter: (a = 5)".to_string()]);
}

#[test]
fn removed_by_filter_follows_filter_per_loop() {
    let props = vec![Prop { key: "Filter".to_string(), value: PropValue::Text("(a > 1)".to_string()) }];
    let actual = NodeActual { rows: 2.0, loops: 2, startup_ms: 0.0, total_ms: 0.0, removed_by_filter: Some(6.0), scan: ScanCounters::default(), buffers: Default::default() };
    let out = with_removed_by_filter(&props, Some(&actual), true);
    assert_eq!(out.len(), 2);
    assert_eq!(out[1].key, "Rows Removed by Filter");
    assert!(matches!(out[1].value, PropValue::Int(3)));
    // No count reported: no line.
    let none = NodeActual { removed_by_filter: None, ..actual.clone() };
    assert_eq!(with_removed_by_filter(&props, Some(&none), true).len(), 1);
    let zero = NodeActual { removed_by_filter: Some(0.0), ..actual.clone() };
    assert_eq!(with_removed_by_filter(&props, Some(&zero), true).len(), 1);
    assert_eq!(with_removed_by_filter(&props, Some(&zero), false).len(), 2);
    let scan = ScanCounters { index_searches: Some(1), heap_blocks: Some(2), ..ScanCounters::default() };
    let keys = |text| -> Vec<String> {
        with_removed_by_filter(&props, Some(&NodeActual { scan: scan.clone(), ..none.clone() }), text).into_iter().map(|p| p.key).collect()
    };
    assert_eq!(keys(true), ["Filter", "Heap Blocks", "Index Searches"]);
    assert_eq!(keys(false), ["Filter", "Exact Heap Blocks", "Lossy Heap Blocks", "Index Searches"]);
    // A count without a Filter property has nowhere to go: no line.
    assert_eq!(with_removed_by_filter(&[], Some(&actual), true).len(), 0);
}

#[test]
fn hashagg_spill_stats_surface_batches_and_disk_usage() {
    let mut plan = seq_scan_plan();
    let child = plan.root.clone();
    plan.root = PlanNode::new(
        NodeKind::Aggregate(Box::new(crate::plan::AggregateNode {
            strategy: AggStrategy::Hashed,
            input: child,
            group_keys: Vec::new(),
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: Vec::new(),
            having: None,
            split: AggSplit::Simple,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        })),
        Vec::new(),
    );
    let run = |format: ExplainFormat, batches: Option<u64>, disk_kb: Option<u64>| {
        let agg_actual = NodeActual {
            rows: 1.0,
            loops: 1,
            startup_ms: 0.0,
            total_ms: 0.0,
            removed_by_filter: None,
            scan: ScanCounters {
                hash_kilobytes: Some(64),
                hash_batches: batches,
                hash_disk_kilobytes: disk_kb,
                ..ScanCounters::default()
            },
            buffers: Default::default(),
        };
        let child_actual = NodeActual {
            rows: 1.0,
            loops: 1,
            startup_ms: 0.0,
            total_ms: 0.0,
            removed_by_filter: None,
            scan: ScanCounters::default(),
            buffers: Default::default(),
        };
        let actual = ActualStats {
            serialization: None,
            triggers: TriggerReport::default(),
            nodes: vec![agg_actual, child_actual],
            execution_ms: 0.1,
        };
        let o = ExplainOptions { format, analyze: true, summary: false, timing: false, ..opts(false) };
        render_analyze(&plan, &o, &ExplainSession::default(), &actual).expect("render").join("\n")
    };
    let one = run(ExplainFormat::Text, Some(1), Some(0));
    assert!(one.contains("Batches: 1  Memory Usage: 64kB\n"), "got:\n{one}");
    assert!(!one.contains("Disk Usage:"), "got:\n{one}");
    let spilled = run(ExplainFormat::Text, Some(4), Some(128));
    assert!(spilled.contains("Batches: 4  Memory Usage: 64kB  Disk Usage: 128kB\n"), "got:\n{spilled}");
    let json_spilled = run(ExplainFormat::Json, Some(4), Some(128));
    assert!(json_spilled.contains("\"HashAgg Batches\": 4"), "got:\n{json_spilled}");
    assert!(json_spilled.contains("\"Peak Memory Usage\": 64"), "got:\n{json_spilled}");
    assert!(json_spilled.contains("\"Disk Usage\": 128"), "got:\n{json_spilled}");
}
