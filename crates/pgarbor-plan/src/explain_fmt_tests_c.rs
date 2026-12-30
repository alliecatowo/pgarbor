use super::fmt_render::expand_sampling_prop;
use super::string_list_tests::{
    plain_node, plan_of, result_leaf, subplan_def, subplan_ref, table_ref, target_meta, text_opts,
};

#[test]
fn bind_ctes_attaches_cte_to_owning_node_without_duplicating_at_root() {
    use crate::plan::{BindCtesNode, CteBind, CteBodyPlan, CteDef, CteScan, JoinType, NestedLoopNode, NodeKind};

    let cte_scan = |cte_id, alias: &str| {
        plain_node(NodeKind::CteScan(CteScan { cte_id, alias: alias.into(), filter: None }))
    };
    let nl = plain_node(NodeKind::NestedLoop(Box::new(NestedLoopNode {
        join_type: JoinType::Inner,
        inner_unique: false,
        outer: cte_scan(1, "z"),
        inner: cte_scan(1, "z1"),
        qual: None,
        inner_params: Vec::new(),
    })));
    let bind_z = plain_node(NodeKind::BindCtes(Box::new(BindCtesNode {
        input: nl,
        binds: vec![CteBind { cte_id: 1, params: Vec::new() }],
        ctes: vec![1],
        subplans: Vec::new(),
    })));
    let mut plan = plan_of(cte_scan(0, "x"), Vec::new());
    plan.ctes = vec![
        CteDef {
            id: 0,
            name: "x".into(),
            body: CteBodyPlan::Recursive {
                non_recursive: result_leaf(),
                recursive: bind_z,
                union_all: true,
                collations: Vec::new(),
            },
            columns: Vec::new(),
            materialize: true,
        },
        CteDef {
            id: 1,
            name: "z".into(),
            body: CteBodyPlan::Query(result_leaf()),
            columns: Vec::new(),
            materialize: true,
        },
    ];
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    assert_eq!(text.matches("CTE z").count(), 1, "{text}");
    let p_nl = text.find("->  Nested Loop").expect("Nested Loop");
    let p_z = text.find("CTE z").expect("CTE z");
    let p_scan_z = text.find("->  CTE Scan on z").expect("CTE Scan on z");
    assert!(p_nl < p_z && p_z < p_scan_z, "expected CTE z on Nested Loop before children:\n{text}");
    assert!(text.contains("                CTE z"), "expected CTE z indented under Nested Loop:\n{text}");
}

#[test]
fn inherited_update_subplan_attaches_to_first_append_child() {
    use crate::plan::{AppendNode, ChangedMember, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind, SeqScan, UpdateSpec};
    use pgarbor_catalog::model::RelKind;

    let child1 = plain_node(NodeKind::SeqScan(SeqScan {
        table: table_ref(401, "inhcld1", "i_1"),
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let child2 = plain_node(NodeKind::SeqScan(SeqScan {
        table: table_ref(402, "inhcld2", "i_2"),
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let app = plain_node(NodeKind::Append(AppendNode { children: vec![child1, child2], ..AppendNode::default() }));
    let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
        op: ModifyOp::Update,
        target: ModifyTarget {
            table: table_ref(400, "inhpar", "i"),
            rt: 1,
            members: vec![
                ChangedMember { rt: 2, table: table_ref(401, "inhcld1", "i_1") },
                ChangedMember { rt: 3, table: table_ref(402, "inhcld2", "i_2") },
            ],
            meta: target_meta(400, "inhpar", RelKind::PartitionedTable),
            checks: Vec::new(),
            wco: Vec::new(),
        },
        input: app,
        rowid_slot: Some(0),
        insert: None,
        update: Some(UpdateSpec {
            assignments: vec![(1, subplan_ref(0))],
            generated: Vec::new(),
            carried: Vec::new(),
        }),
        returning: Vec::new(),
        returning_extra_from: None,
        target_system: Vec::new(),
        returning_system: Vec::new(),
        returning_versions: false,
        returning_routed_system: false,
        returning_routed_old_system: false,
        merge: None,
    })));
    let plan = plan_of(mt, vec![subplan_def(0, 0, result_leaf())]);
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    let p_c1 = text.find("Seq Scan on inhcld1 i_1").expect("child1");
    let p_s1 = text.find("SubPlan 1").expect("SubPlan 1");
    let p_c2 = text.find("Seq Scan on inhcld2 i_2").expect("child2");
    assert!(p_c1 < p_s1 && p_s1 < p_c2, "expected SubPlan 1 under first Append child:\n{text}");
}

#[test]
fn barrier_view_gate_hoists_only_for_view_update_not_offset_zero() {
    use crate::plan::{
        FilterNode, ModifyOp, ModifyTableNode, ModifyTarget, NodeKind, ProjectNode, SeqScan, ShownProject,
        SubqueryScan, ViewAccess,
    };
    use pgarbor_catalog::model::RelKind;

    let make_plan = |target_oid: u32, scan_oid: u32, sq_level: u32, with_view_access: bool| {
        let scan = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(scan_oid, "t1", "t1_1"),
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: Vec::new(),
            sample: None,
            tid: None,
        }));
        let mut gate = plain_node(NodeKind::Filter(Box::new(FilterNode {
            input: scan,
            predicate: subplan_ref(0),
            gate: true,
        })));
        gate.level = sq_level;
        let mut sq = ProjectNode::new(gate, Vec::new());
        sq.scan = Some(Box::new(SubqueryScan { level: 0, rt_index: 2, width: 1, merged: false, whole: false, copied: false }));
        sq.shown = Some(ShownProject::Subquery { alias: "v1".into() });
        let mut sq_node = plain_node(NodeKind::Project(Box::new(sq)));
        sq_node.level = sq_level;
        let mt = plain_node(NodeKind::ModifyTable(Box::new(ModifyTableNode {
            op: ModifyOp::Update,
            target: ModifyTarget {
                table: table_ref(target_oid, "t1", "t1"),
                rt: 1,
                members: Vec::new(),
                meta: target_meta(target_oid, "t1", RelKind::Table),
                checks: Vec::new(),
                wco: Vec::new(),
            },
            input: sq_node,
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
            merge: None,
        })));
        let mut init = subplan_def(0, 0, result_leaf());
        init.n_params = 0;
        init.is_initplan = true;
        let mut plan = plan_of(mt, vec![init]);
        if with_view_access {
            plan.view_access.push(ViewAccess { view: 999, select_cols: Vec::new(), check_as: None });
        }
        plan
    };

    for sq_level in [0, 1] {
        let hoisted = super::render(&make_plan(500, 500, sq_level, true), &text_opts(), &super::ExplainSession::default())
            .expect("hoisted")
            .join("\n");
        let p_upd = hoisted.find("Update on t1").expect("Update");
        let p_init = hoisted.find("  InitPlan 1").expect("hoisted InitPlan 1");
        let p_sq = hoisted.find("Subquery Scan on v1").expect("Subquery Scan");
        assert!(p_upd < p_init && p_init < p_sq, "level={sq_level}: expected InitPlan 1 hoisted onto Update:\n{hoisted}");

        let kept_in_subquery = super::render(&make_plan(500, 501, sq_level, false), &text_opts(), &super::ExplainSession::default())
            .expect("kept")
            .join("\n");
        let p_sq2 = kept_in_subquery.find("Subquery Scan on v1").expect("Subquery Scan");
        let p_init2 = kept_in_subquery.find("InitPlan 1").expect("InitPlan 1");
        assert!(p_sq2 < p_init2, "level={sq_level}: expected OFFSET 0 InitPlan 1 inside Subquery Scan:\n{kept_in_subquery}");
    }
}

#[test]
fn merge_keeps_unpruned_target_partition_after_setrefs_clears_vars() {
    use crate::plan::{
        AppendNode, ChangedMember, JoinType, MergeSpec, ModifyOp, ModifyTableNode, ModifyTarget, NestedLoopNode,
        NodeKind, SeqScan,
    };
    use pgarbor_catalog::model::RelKind;

    let part1_target = plain_node(NodeKind::SeqScan(SeqScan {
        table: table_ref(201, "part_abc_1", "part_abc_1"),
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let target_append = plain_node(NodeKind::Append(AppendNode {
        children: vec![part1_target],
        merge: Vec::new(),
        rels: Vec::new(),
        prune: None,
        removed: 1,
        partitionwise: false,
    }));
    let part1_src = plain_node(NodeKind::SeqScan(SeqScan {
        table: table_ref(201, "part_abc_1", "pt1"),
        filter: None,
        with_rowid: true,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    let join = plain_node(NodeKind::NestedLoop(Box::new(NestedLoopNode {
        join_type: JoinType::Inner,
        inner_unique: false,
        outer: target_append,
        inner: part1_src,
        qual: None,
        inner_params: Vec::new(),
    })));
    let target = ModifyTarget {
        table: table_ref(200, "part_abc", "part_abc"),
        rt: 1,
        members: vec![
            ChangedMember { rt: 4, table: table_ref(201, "part_abc_1", "part_abc_1") },
            ChangedMember { rt: 5, table: table_ref(202, "part_abc_2", "part_abc_2") },
        ],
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
        merge: Some(MergeSpec {
            source_marker_slot: 1,
            target_slots: Vec::new(),
            on_condition: None,
            actions: Vec::new(),
        }),
    })));
    let text = super::render(&plan_of(mt, Vec::new()), &text_opts(), &super::ExplainSession::default())
        .expect("render")
        .join("\n");
    assert!(text.contains("Merge on part_abc_1"), "expected live partition:\n{text}");
    assert!(!text.contains("Merge on part_abc_2"), "unexpected pruned partition:\n{text}");
}

#[test]
fn attach_ctes_prop_attaches_cte_to_subquery_child_and_hides_marker() {
    use crate::explain::ATTACH_CTES_PROP;
    use crate::plan::{CteBodyPlan, CteDef, NodeKind, ProjectNode, Prop, PropValue, SeqScan, ShownProject};

    let mut inner = plain_node(NodeKind::SeqScan(SeqScan {
        table: table_ref(100, "int8_tbl", "i8"),
        filter: None,
        with_rowid: false,
        system: Vec::new(),
        needed: Vec::new(),
        sample: None,
        tid: None,
    }));
    inner.props.push(Prop { key: ATTACH_CTES_PROP.into(), value: PropValue::List(vec!["0".into()]) });
    let mut sq = plain_node(NodeKind::Project(Box::new(ProjectNode {
        input: inner,
        exprs: Vec::new(),
        scan: None,
        shown: Some(ShownProject::Subquery { alias: "ss".into() }),
        keep_input: false,
    })));
    sq.vars.clear();
    let mut plan = plan_of(sq, Vec::new());
    plan.ctes = vec![CteDef {
        id: 0,
        name: "t_cte".into(),
        body: CteBodyPlan::Query(result_leaf()),
        columns: Vec::new(),
        materialize: true,
    }];
    let text = super::render(&plan, &text_opts(), &super::ExplainSession::default()).expect("render").join("\n");
    let p_ss = text.find("Subquery Scan on ss").expect("ss");
    let p_i8 = text.find("->  Seq Scan on int8_tbl i8").expect("i8");
    let p_cte = text.find("CTE t_cte").expect("CTE t_cte");
    assert!(p_ss < p_i8 && p_i8 < p_cte, "expected CTE t_cte under i8:\n{text}");
    assert!(!text.contains(ATTACH_CTES_PROP), "internal marker leaked:\n{text}");
}

#[test]
fn sample_scan_non_text_formats_emit_pg18_sampling_properties() {
    use crate::plan::{NodeKind, Prop, PropValue, SeqScan};
    use pgarbor_sql::ir::{BoundExpr, ExplainFormat, ExplainOptions, SampleMethod, TableSample};
    use pgarbor_types::TypeId;

    let make_plan = |sampling: &str, with_repeat: bool| {
        let mut scan = plain_node(NodeKind::SeqScan(SeqScan {
            table: table_ref(100, "t_sample", "t_sample"),
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: Vec::new(),
            sample: Some(Box::new(TableSample {
                method: SampleMethod::Bernoulli,
                percent: BoundExpr::constant(pgarbor_types::Datum::Float4(10.0), TypeId::FLOAT4),
                repeatable: with_repeat
                    .then(|| BoundExpr::constant(pgarbor_types::Datum::Float8(1.0), TypeId::FLOAT8)),
            })),
            tid: None,
        }));
        scan.props.push(Prop { key: "Sampling".into(), value: PropValue::Text(sampling.into()) });
        plan_of(scan, Vec::new())
    };

    let plan_rep = make_plan("bernoulli (10) REPEATABLE (1)", true);
    let plan_plain = make_plan("system ((1 + 1))", false);
    let session = super::ExplainSession::default();

    let json = super::render(&plan_rep, &ExplainOptions { format: ExplainFormat::Json, costs: false, ..ExplainOptions::default() }, &session)
        .expect("json")
        .join("\n");
    assert!(json.contains("\"Node Type\": \"Sample Scan\""), "{json}");
    assert!(json.contains("\"Sampling Method\": \"bernoulli\""), "{json}");
    assert!(json.contains("\"Sampling Parameters\": [\"10\"]"), "{json}");
    assert!(json.contains("\"Repeatable Seed\": \"1\""), "{json}");
    assert!(!json.contains("\"Sampling\":"), "{json}");

    let yaml = super::render(&plan_rep, &ExplainOptions { format: ExplainFormat::Yaml, costs: false, ..ExplainOptions::default() }, &session)
        .expect("yaml")
        .join("\n");
    assert!(yaml.contains("Sampling Method: \"bernoulli\""), "{yaml}");
    assert!(yaml.contains("Sampling Parameters: \n"), "{yaml}");
    assert!(yaml.contains("- \"10\""), "{yaml}");
    assert!(yaml.contains("Repeatable Seed: \"1\""), "{yaml}");

    let xml = super::render(&plan_plain, &ExplainOptions { format: ExplainFormat::Xml, costs: false, ..ExplainOptions::default() }, &session)
        .expect("xml")
        .join("\n");
    assert!(xml.contains("<Sampling-Method>system</Sampling-Method>"), "{xml}");
    assert!(xml.contains("<Sampling-Parameters>"), "{xml}");
    assert!(xml.contains("<Item>(1 + 1)</Item>"), "{xml}");
    assert!(!xml.contains("Repeatable-Seed"), "{xml}");
}

#[test]
fn expand_sampling_prop_splits_top_level_commas_and_respects_quotes() {
    use crate::plan::PropValue;

    let props = expand_sampling_prop(
        r#"custom ('a, b', "c, ) d", "e""f", fn(1, 2), 'it''s, fine') REPEATABLE (42)"#,
    )
    .expect("expand");
    assert_eq!(props.len(), 3);
    assert_eq!(props[0].key, "Sampling Method");
    assert_eq!(props[0].value, PropValue::Text("custom".into()));
    assert_eq!(props[1].key, "Sampling Parameters");
    assert_eq!(
        props[1].value,
        PropValue::List(vec![
            "'a, b'".into(),
            r#""c, ) d""#.into(),
            r#""e""f""#.into(),
            "fn(1, 2)".into(),
            "'it''s, fine'".into(),
        ])
    );
    assert_eq!(props[2].key, "Repeatable Seed");
    assert_eq!(props[2].value, PropValue::Text("42".into()));

    let single = expand_sampling_prop("system (10)").expect("single");
    assert_eq!(single.len(), 2);
    assert_eq!(single[1].value, PropValue::List(vec!["10".into()]));

    let empty = expand_sampling_prop("custom ()").expect("empty");
    assert_eq!(empty[1].value, PropValue::List(vec![]));
}
