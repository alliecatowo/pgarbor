use super::*;

#[test]
fn non_plannable_statement_is_rejected_with_0a000() {
    let err = ensure_plannable(&BoundStatement::Empty).expect_err("empty statement is not plannable");
    assert!(err.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "EXPLAIN of this statement is not supported");
}

#[test]
fn text_format_gives_one_row_per_line() {
    let lines = vec!["Result  (cost=0.00..0.01 rows=1 width=4)".to_string(), "  Output: 1".to_string()];
    let desc = output_column(ExplainFormat::Text);
    assert_eq!(desc.name, "QUERY PLAN");
    assert_eq!(desc.type_id, TypeId::TEXT);
    let rows = output_rows(ExplainFormat::Text, lines.clone());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], vec![Datum::Text(lines[0].clone())]);
    assert_eq!(rows[1], vec![Datum::Text(lines[1].clone())]);
}

#[test]
fn json_format_gives_one_json_row() {
    let lines = vec!["[".to_string(), "  {".to_string(), "]".to_string()];
    let desc = output_column(ExplainFormat::Json);
    assert_eq!(desc.type_id, TypeId::JSON);
    let rows = output_rows(ExplainFormat::Json, lines);
    assert_eq!(rows, vec![vec![Datum::Json("[\n  {\n]".to_string())]]);
}

#[test]
fn yaml_format_gives_one_text_row_for_the_whole_document() {
    let lines = vec!["- Plan: ".to_string(), "    Node Type: \"Seq Scan\"".to_string()];
    let desc = output_column(ExplainFormat::Yaml);
    assert_eq!(desc.type_id, TypeId::TEXT);
    let rows = output_rows(ExplainFormat::Yaml, lines);
    assert_eq!(rows, vec![vec![Datum::Text("- Plan: \n    Node Type: \"Seq Scan\"".to_string())]]);
}

#[test]
fn documents_of_a_rewritten_statement_become_one() {
    let doc = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<String>>();
    let json = vec![doc(&["[", "  {", "  }", "]"]); 2];
    assert_eq!(merge_documents(ExplainFormat::Json, json), doc(&["[", "  {", "  },", "  {", "  }", "]"]));
    assert_eq!(merge_documents(ExplainFormat::Json, Vec::new()), doc(&["[", "]"]));
    let text = vec![doc(&["Insert on t"]), doc(&["Insert on l"])];
    assert_eq!(merge_documents(ExplainFormat::Text, text), doc(&["Insert on t", "", "Insert on l"]));
    assert_eq!(merge_documents(ExplainFormat::Text, Vec::new()), doc(&["Query rewrites to nothing"]));
    assert_eq!(merge_documents(ExplainFormat::Yaml, Vec::new()), Vec::<String>::new());
}

#[test]
fn json_format_with_no_lines_is_one_empty_document_row() {
    let rows = output_rows(ExplainFormat::Json, Vec::new());
    assert_eq!(rows, vec![vec![Datum::Json(String::new())]]);
}

#[test]
fn renumber_after_start_prune_shifts_numerically_and_strips_pruned_merge_sort_key() {
    use pgarbor_catalog::invalidation::PlanDeps;
    use pgarbor_plan::plan::{AppendNode, NodeKind, Plan, PlanKind, PlanNode, Prop, PropValue, SeqScan, SortKeySpec, TableRef};

    let mk_scan = |oid: u32, name: &str, alias: &str| {
        PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    oid,
                    schema: "public".into(),
                    name: name.into(),
                    alias: alias.into(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                filter: None,
                with_rowid: false,
                system: Vec::new(),
                needed: Vec::new(),
                sample: None,
                tid: None,
            }),
            Vec::new(),
        )
    };
    let mk_plan = |root: PlanNode| Plan {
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
        catalog_version: Default::default(),
    };
    let mk_sort_prop = |text: &str| Prop { key: "Sort Key".into(), value: PropValue::List(vec![text.into()]) };
    let merge_key = SortKeySpec {
        expr: pgarbor_sql::ir::BoundExpr::input_ref(0, TypeId::INT4),
        descending: false,
        nulls_first: false,
        collation: 0,
        using_op: None,
    };

    // Single-append compaction: stable_qual_pruning_2 -> stable_qual_pruning_1.
    let before_simple = mk_plan(PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![
                mk_scan(1, "stable_qual_pruning1", "stable_qual_pruning_1"),
                mk_scan(2, "stable_qual_pruning2", "stable_qual_pruning_2"),
                mk_scan(3, "stable_qual_pruning3", "stable_qual_pruning_3"),
            ],
            removed: 0,
            ..AppendNode::default()
        }),
        Vec::new(),
    ));
    let mut after_simple = mk_plan(PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![mk_scan(2, "stable_qual_pruning2", "stable_qual_pruning_2")],
            removed: 2,
            ..AppendNode::default()
        }),
        Vec::new(),
    ));
    renumber_after_start_prune(&before_simple, &mut after_simple);
    let NodeKind::Append(a) = &after_simple.root.kind else { unreachable!() };
    let NodeKind::SeqScan(s) = &a.children[0].kind else { unreachable!() };
    assert_eq!(s.table.alias, "stable_qual_pruning_1");

    // Multi-digit numeric shift + single-pass rewrite + pruned Merge Append Sort Key stripping.
    let mut before_ma = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![
                mk_scan(11, "p_3_1", "p_11"),
                mk_scan(12, "p_3_2", "p_12"),
                mk_scan(13, "p_3_3", "p_13"),
            ],
            merge: vec![merge_key.clone()],
            removed: 0,
            ..AppendNode::default()
        }),
        Vec::new(),
    );
    before_ma.props.push(mk_sort_prop("p_11.a"));
    let before = mk_plan(PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![
                mk_scan(1, "p_1", "p_1"),
                mk_scan(2, "p_2", "p_2"),
                mk_scan(4, "p_3_1", "p_4"),
                mk_scan(5, "p_3_2", "p_5"),
                mk_scan(6, "p_3_3", "p_6"),
                mk_scan(8, "p_1", "p_8"),
                mk_scan(9, "p_2", "p_9"),
                before_ma,
            ],
            ..AppendNode::default()
        }),
        Vec::new(),
    ));
    let mut after_ma = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![mk_scan(12, "p_3_2", "p_12"), mk_scan(13, "p_3_3", "p_13")],
            merge: vec![merge_key],
            removed: 1,
            ..AppendNode::default()
        }),
        Vec::new(),
    );
    after_ma.props.push(mk_sort_prop("p_11.a"));
    let mut after_root = PlanNode::new(
        NodeKind::Append(AppendNode {
            children: vec![
                mk_scan(2, "p_2", "p_2"),
                mk_scan(4, "p_3_1", "p_4"),
                mk_scan(5, "p_3_2", "p_5"),
                mk_scan(9, "p_2", "p_9"),
                after_ma,
            ],
            removed: 2,
            ..AppendNode::default()
        }),
        Vec::new(),
    );
    after_root.props.push(Prop { key: "Output".into(), value: PropValue::List(vec!["p_7.a".into()]) });
    let mut after = mk_plan(after_root);
    renumber_after_start_prune(&before, &mut after);
    assert_eq!(after.root.props[0].value, PropValue::List(vec!["p_5.a".into()]));
    let NodeKind::Append(top) = &after.root.kind else { unreachable!() };
    fn alias_at(n: &PlanNode) -> &str {
        match &n.kind {
            NodeKind::SeqScan(s) => s.table.alias.as_str(),
            _ => unreachable!(),
        }
    }
    assert_eq!(alias_at(&top.children[0]), "p_1");
    assert_eq!(alias_at(&top.children[1]), "p_3");
    assert_eq!(alias_at(&top.children[2]), "p_4");
    assert_eq!(alias_at(&top.children[3]), "p_6");
    let NodeKind::Append(ma) = &top.children[4].kind else { unreachable!() };
    assert_eq!(alias_at(&ma.children[0]), "p_8");
    assert_eq!(alias_at(&ma.children[1]), "p_9");
    assert_eq!(top.children[4].props[0].value, PropValue::List(vec!["a".into()]));
}
