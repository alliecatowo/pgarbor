use super::unique_rtable_name;

#[test]
fn unique_rtable_name_respects_namedatalen_and_utf8() {
    let max_ascii = "x".repeat(63);
    let dedup1 = unique_rtable_name(&max_ascii, 1);
    assert_eq!(dedup1.len(), 63);
    assert_eq!(dedup1, format!("{}_1", "x".repeat(61)));
    let dedup10 = unique_rtable_name(&max_ascii, 10);
    assert_eq!(dedup10.len(), 63);
    assert_eq!(dedup10, format!("{}_10", "x".repeat(60)));
    assert_eq!(unique_rtable_name("t", 1), "t_1");
    let utf8 = format!("{}\u{00e9}", "a".repeat(60));
    let dedup_utf8 = unique_rtable_name(&utf8, 1);
    assert!(dedup_utf8.len() < 64);
    assert!(dedup_utf8.ends_with("_1"));
    assert_eq!(dedup_utf8, format!("{}_1", "a".repeat(60)));
}

#[test]
fn multilevel_partition_sub_append_counts_intermediate_parents() {
    use crate::context::{PlanContext, PlanOptions};
    use crate::inherit::AppendRel;
    use crate::plan::{AggSplit, AggStrategy, AggregateNode, AppendNode, GatherNode, SeqScan};
    use pgarbor_catalog::testing;
    use pgarbor_types::TypeId;

    let (_kv, env) = testing::bootstrapped().expect("bootstrapped");
    let opts = PlanOptions {
        for_explain: true,
        enable_partitionwise_aggregate: true,
        ..PlanOptions::default()
    };
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: opts,
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = super::PlannerState::new(&ctx);
    st.range_names.push(vec![
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
        ("pagg_tab_ml".into(), vec!["a".into()]),
    ]);
    // root=1, p1=2, p2=3, p2_s1=4, p2_s2=5, p3=6, p3_s1=7, p3_s2=8
    for (child, parent, oid) in [(2, 1, 12), (3, 1, 13), (4, 3, 14), (5, 3, 15), (6, 1, 16), (7, 6, 17), (8, 6, 18)] {
        st.append_rels.insert((0, child), AppendRel { parent, table: oid });
    }
    let leaf = |rt: u32, oid: u32, name: &str| {
        let mut n = super::PlanNode::new(
            super::NodeKind::SeqScan(SeqScan {
                table: super::TableRef {
                    oid,
                    schema: "public".into(),
                    name: name.into(),
                    alias: "pagg_tab_ml".into(),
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
        );
        n.vars.push(pgarbor_sql::ir::BoundExpr::column(0, rt, 1, TypeId::INT4));
        n
    };
    let sub_append = |c1, c2| {
        super::PlanNode::new(
            super::NodeKind::Append(AppendNode { children: vec![c1, c2], ..AppendNode::default() }),
            Vec::new(),
        )
    };
    let mut root = super::PlanNode::new(
        super::NodeKind::Append(AppendNode {
            children: vec![
                leaf(2, 12, "pagg_tab_ml_p1"),
                sub_append(leaf(7, 17, "pagg_tab_ml_p3_s1"), leaf(8, 18, "pagg_tab_ml_p3_s2")),
                sub_append(leaf(4, 14, "pagg_tab_ml_p2_s1"), leaf(5, 15, "pagg_tab_ml_p2_s2")),
            ],
            partitionwise: true,
            ..AppendNode::default()
        }),
        Vec::new(),
    );
    super::name_ranges(&mut st, &mut root);
    let super::NodeKind::Append(top) = &root.kind else { unreachable!() };
    let super::NodeKind::SeqScan(p1) = &top.children[0].kind else { unreachable!() };
    let super::NodeKind::Append(p3) = &top.children[1].kind else { unreachable!() };
    let super::NodeKind::Append(p2) = &top.children[2].kind else { unreachable!() };
    let super::NodeKind::SeqScan(p3_s1) = &p3.children[0].kind else { unreachable!() };
    let super::NodeKind::SeqScan(p3_s2) = &p3.children[1].kind else { unreachable!() };
    let super::NodeKind::SeqScan(p2_s1) = &p2.children[0].kind else { unreachable!() };
    let super::NodeKind::SeqScan(p2_s2) = &p2.children[1].kind else { unreachable!() };
    assert_eq!(p1.table.alias, "pagg_tab_ml");
    assert_eq!(p2_s1.table.alias, "pagg_tab_ml_2");
    assert_eq!(p2_s2.table.alias, "pagg_tab_ml_3");
    assert_eq!(p3_s1.table.alias, "pagg_tab_ml_5");
    assert_eq!(p3_s2.table.alias, "pagg_tab_ml_6");

    // Flat Append under Gather -> Partial HashAggregate drops root RTE alias so p1 stays unsuffixed.
    st.range_names[0] = vec![
        ("pagg_tab_para".into(), vec!["x".into()]),
        ("pagg_tab_para".into(), vec!["x".into()]),
        ("pagg_tab_para".into(), vec!["x".into()]),
    ];
    st.append_rels.clear();
    let flat = super::PlanNode::new(
        super::NodeKind::Append(AppendNode {
            children: vec![
                leaf(2, 22, "pagg_tab_para_p1"),
                leaf(3, 23, "pagg_tab_para_p2"),
            ],
            rels: vec![1],
            ..AppendNode::default()
        }),
        Vec::new(),
    );
    let partial = super::PlanNode::new(
        super::NodeKind::Aggregate(Box::new(AggregateNode {
            strategy: AggStrategy::Hashed,
            input: flat,
            group_keys: vec![pgarbor_sql::ir::BoundExpr::column(0, 1, 1, TypeId::INT4)],
            aggs: Vec::new(),
            grouping_sets: None,
            expected_groups: Vec::new(),
            having: None,
            split: AggSplit::Partial,
            rollups: Vec::new(),
            dependent: Vec::new(),
            key_order: Vec::new(),
        })),
        Vec::new(),
    );
    let mut gather = super::PlanNode::new(
        super::NodeKind::Gather(Box::new(GatherNode {
            input: partial,
            workers: 2,
            single_copy: false,
            merge: Vec::new(),
            hidden: false,
            serial: Vec::new(),
            append_aware: true,
        })),
        Vec::new(),
    );
    crate::optimizer::parallel_append_agg::push(&st, &mut gather);
    super::name_ranges(&mut st, &mut gather);
    let super::NodeKind::Gather(g) = &gather.kind else { unreachable!() };
    let super::NodeKind::Append(app) = &g.input.kind else { unreachable!() };
    assert!(app.rels.is_empty());
    let super::NodeKind::Aggregate(a1) = &app.children[0].kind else { unreachable!() };
    let super::NodeKind::Aggregate(a2) = &app.children[1].kind else { unreachable!() };
    let super::NodeKind::SeqScan(q1) = &a1.input.kind else { unreachable!() };
    let super::NodeKind::SeqScan(q2) = &a2.input.kind else { unreachable!() };
    assert_eq!(q1.table.alias, "pagg_tab_para");
    assert_eq!(q2.table.alias, "pagg_tab_para_1");
}

#[test]
fn rtable_order_grouping_union_all_and_partitioned_update_stand_ins() {
    use crate::context::{PlanContext, PlanOptions};
    use crate::explain_fmt::{render, ExplainSession};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

    let (mut kv, mut env) = testing::bootstrapped().expect("bootstrapped");
    for ddl in [
        "create table ec1 (f1 int4 primary key, f2 int4, ff int8)",
        "create index ec1_expr1 on ec1 ((ff + 1))",
        "create index ec1_expr2 on ec1 ((ff + 2 + 1))",
        "create index ec1_expr3 on ec1 ((ff + 3 + 1))",
        "create index ec1_expr4 on ec1 ((ff + 4))",
        "create table gstest5 (id integer primary key, v integer)",
        "create table ab (a int not null, b int not null) partition by list (a)",
        "create table ab_a1 partition of ab for values in (1) partition by list (b)",
        "create table ab_a1_b1 partition of ab_a1 for values in (1)",
        "create table ab_a1_b2 partition of ab_a1 for values in (2)",
        "create table ab_a1_b3 partition of ab_a1 for values in (3)",
        "create table ab_a2 partition of ab for values in (2) partition by list (b)",
        "create table ab_a2_b1 partition of ab_a2 for values in (1)",
        "create table ab_a2_b2 partition of ab_a2 for values in (2)",
        "create table ab_a2_b3 partition of ab_a2 for values in (3)",
        "create table ab_a3 partition of ab for values in (3) partition by list (b)",
        "create table ab_a3_b1 partition of ab_a3 for values in (1)",
        "create table ab_a3_b2 partition of ab_a3 for values in (2)",
        "create table ab_a3_b3 partition of ab_a3 for values in (3)",
        "create index on ab (a)",
        "create table xy_1 (x int, y int)",
        "create table int4_tbl (f1 int4)",
        "create table inhpar (f1 int primary key, f2 name) partition by range (f1)",
        "create table inhcld1 partition of inhpar for values from (1) to (5)",
        "create table inhcld2 partition of inhpar for values from (5) to (100)",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("ddl");
        env = next;
    }
    let explain = |sql: &str, verbose: bool, tweak: &dyn Fn(&mut PlanOptions)| -> String {
        let raw = pgarbor_sql::parse_one(sql).expect("parse");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
        let mut options = PlanOptions {
            for_explain: true,
            verbose,
            ..PlanOptions::default()
        };
        tweak(&mut options);
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::plan(&bound.statement, &ctx).expect("plan");
        let opts = ExplainOptions {
            format: ExplainFormat::Text,
            costs: false,
            verbose,
            ..ExplainOptions::default()
        };
        render(&plan, &opts, &ExplainSession::default()).expect("render").join("\n")
    };

    // 1. equivclass:307 & 369: base ec1 keeps bare alias; union children take _1.._3, _4.._6.
    let ec307 = explain(
        "select * from ec1, \
         (select ff + 1 as x from (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
          union all select ff + 4 as x from ec1) as ss1, \
         (select ff + 1 as x from (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
          union all select ff + 4 as x from ec1) as ss2 \
         where ss1.x = ec1.f1 and ss1.x = ss2.x and ec1.ff = 42::int8",
        false,
        &|o| {
            o.enable_hashjoin = false;
            o.enable_nestloop = false;
            o.enable_mergejoin = true;
        },
    );
    assert!(ec307.contains("on ec1\n") || ec307.ends_with("on ec1"), "ec307:\n{ec307}");
    assert!(ec307.contains("ec1_expr2 on ec1 ec1_1"), "ec307:\n{ec307}");
    assert!(ec307.contains("ec1_expr3 on ec1 ec1_2"), "ec307:\n{ec307}");
    assert!(ec307.contains("ec1_expr4 on ec1 ec1_3"), "ec307:\n{ec307}");
    assert!(ec307.contains("ec1_expr2 on ec1 ec1_4"), "ec307:\n{ec307}");
    assert!(ec307.contains("ec1_expr3 on ec1 ec1_5"), "ec307:\n{ec307}");
    assert!(ec307.contains("ec1_expr4 on ec1 ec1_6"), "ec307:\n{ec307}");
    assert!(!ec307.contains("Seq Scan on ec1 ec1_6"), "base ec1 should not be ec1_6:\n{ec307}");
    assert!(!ec307.contains("ec1_pkey on ec1 ec1_6"), "base ec1 should not be ec1_6:\n{ec307}");

    let ec369 = explain(
        "select * from ec1, \
         (select ff + 1 as x from (select ff + 2 as ff from ec1 union all select ff + 3 as ff from ec1) ss0 \
          union all select ff + 4 as x from ec1) as ss1 \
         where ss1.x = ec1.f1 and ec1.ff = 42::int8",
        false,
        &|o| {
            o.enable_hashjoin = false;
            o.enable_nestloop = false;
            o.enable_mergejoin = true;
        },
    );
    assert!(ec369.contains("on ec1 ec1_1"), "ec369:\n{ec369}");
    assert!(ec369.contains("on ec1 ec1_2"), "ec369:\n{ec369}");
    assert!(ec369.contains("on ec1 ec1_3"), "ec369:\n{ec369}");
    assert!(ec369.contains("Seq Scan on ec1\n") || ec369.contains("Index Scan using ec1_pkey on ec1\n"), "ec369:\n{ec369}");

    // 2. groupingsets:2405 & 2455: SubPlan 3 keeps bare t2 (GROUPING() subplans do not consume t2/t2_1).
    let gs = explain(
        "select grouping((select t1.v from gstest5 t2 where id = t1.id)), \
         (select t1.v from gstest5 t2 where id = t1.id) as s \
         from gstest5 t1 group by grouping sets(v, s) \
         order by case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0 \
         then (select t1.v from gstest5 t2 where id = t1.id) else null end nulls first",
        true,
        &|_| {},
    );
    assert!(gs.contains("gstest5 t2\n"), "gs:\n{gs}");
    assert!(gs.contains("t2.id = t1.id"), "gs:\n{gs}");
    assert!(!gs.contains("t2_2"), "gs:\n{gs}");

    // 3. partition_prune:2939, 2986, 3045: outer subquery RTE claims bare ab; flattened leaves precede nested Append.
    let pp2939 = explain(
        "select * from (select * from ab where a = 1 union all select * from ab) ab where b = (select 1)",
        false,
        &|_| {},
    );
    assert!(pp2939.contains("ab_a1_b1 ab_11"), "pp2939:\n{pp2939}");
    assert!(pp2939.contains("ab_a1_b2 ab_12"), "pp2939:\n{pp2939}");
    assert!(pp2939.contains("ab_a1_b3 ab_13"), "pp2939:\n{pp2939}");
    assert!(pp2939.contains("Seq Scan on ab_a1_b1 ab_1"), "pp2939:\n{pp2939}");
    assert!(pp2939.contains("Seq Scan on ab_a3_b3 ab_9"), "pp2939:\n{pp2939}");

    let pp2986 = explain(
        "select * from (select * from ab where a = 1 union all (values(10,5)) union all select * from ab) ab where b = (select 1)",
        false,
        &|_| {},
    );
    assert!(pp2986.contains("ab_a1_b1 ab_11"), "pp2986:\n{pp2986}");
    assert!(pp2986.contains("Seq Scan on ab_a1_b1 ab_1"), "pp2986:\n{pp2986}");
    assert!(pp2986.contains("Seq Scan on ab_a3_b3 ab_9"), "pp2986:\n{pp2986}");

    let pp3045 = explain(
        "select * from (select tableoid::regclass,a,b from ab union all select tableoid::regclass,x,y from xy_1 union all select tableoid::regclass,a,b from ab) ab where a = 1 and b = (select -10)",
        false,
        &|o| {
            o.enable_bitmapscan = false;
            o.enable_indexscan = false;
        },
    );
    assert!(pp3045.contains("Seq Scan on ab_a1_b1 ab_1"), "pp3045:\n{pp3045}");
    assert!(pp3045.contains("Seq Scan on ab_a1_b3 ab_3"), "pp3045:\n{pp3045}");
    assert!(pp3045.contains("Seq Scan on xy_1"), "pp3045:\n{pp3045}");
    assert!(pp3045.contains("Seq Scan on ab_a1_b1 ab_4"), "pp3045:\n{pp3045}");
    assert!(pp3045.contains("Seq Scan on ab_a1_b3 ab_6"), "pp3045:\n{pp3045}");

    // 4. inherit:2088: partitioned UPDATE assignment SubPlan 1 resolves parent i to first child i_1.
    let inh = explain(
        "update inhpar i set (f1, f2) = (select i.f1, i.f2 || '-' from int4_tbl limit 1)",
        true,
        &|_| {},
    );
    assert!(inh.contains("Output: (i_1.f1), (((i_1.f2)::text || '-'::text))"), "inh:\n{inh}");
    assert!(inh.contains("Output: i_1.f1, ((i_1.f2)::text || '-'::text)"), "inh:\n{inh}");
}

#[test]
fn nonpushed_full_partial_agg_keeps_parent_alias_and_returning_keeps_first_member() {
    use crate::context::{PlanContext, PlanOptions};
    use crate::explain_fmt::{render, ExplainSession};
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

    let (mut kv, mut env) = testing::bootstrapped().expect("bootstrapped");
    for ddl in [
        "create table pagg_u (x int, y int) partition by range (x)",
        "create table pagg_u_p1 partition of pagg_u for values from (0) to (10) with (parallel_workers = 0)",
        "create table pagg_u_p2 partition of pagg_u for values from (10) to (20) with (parallel_workers = 0)",
        "create table pagg_u_p3 partition of pagg_u for values from (20) to (30) with (parallel_workers = 0)",
        "create table p_ret (a int, b text) partition by list (a)",
        "create table p_ret_1 partition of p_ret for values in (1)",
        "create table p_ret_2 partition of p_ret for values in (2)",
        "create table w_t (a int)",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("ddl");
        env = next;
    }
    let explain = |sql: &str, params: Vec<(pgarbor_types::Datum, pgarbor_types::TypeId)>, verbose: bool, p_opts: &dyn Fn(&mut PlanOptions)| -> String {
        let param_vals: Vec<pgarbor_types::Datum> = params.iter().map(|(d, _)| d.clone()).collect();
        let param_types: Vec<pgarbor_types::TypeId> = params.iter().map(|(_, t)| *t).collect();
        let raw = pgarbor_sql::parse_one(sql).expect("parse");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: param_types.clone(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
        let mut options = PlanOptions {
            for_explain: true,
            verbose,
            start_params: (!param_vals.is_empty()).then_some(param_vals),
            ..PlanOptions::default()
        };
        p_opts(&mut options);
        let ctx = PlanContext {
            env: &env,
            param_types,
            param_values: None,
            options,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::plan(&bound.statement, &ctx).expect("plan");
        let opts = ExplainOptions {
            format: ExplainFormat::Text,
            costs: false,
            verbose,
            ..ExplainOptions::default()
        };
        render(&plan, &opts, &ExplainSession::default()).expect("render").join("\n")
    };

    // 1. Non-pushed Partial HashAggregate keeps root RTE pagg_u so children are pagg_u_1..3.
    let pagg = explain(
        "select x, sum(y) from pagg_u group by x",
        Vec::new(),
        false,
        &|o| {
            o.enable_partitionwise_aggregate = true;
            o.parallel.workers_per_gather = 2;
            o.parallel.setup_cost = 0.0;
            o.parallel.tuple_cost = 0.0;
            o.parallel.min_table_scan_pages = 0.0;
        },
    );
    assert!(pagg.contains("pagg_u_p1 pagg_u_1"), "pagg:\n{pagg}");
    assert!(pagg.contains("pagg_u_p2 pagg_u_2"), "pagg:\n{pagg}");
    assert!(pagg.contains("pagg_u_p3 pagg_u_3"), "pagg:\n{pagg}");

    // 2. Pruned UPDATE ... RETURNING keeps first member p_ret_1 so p_ret_2 stays bare and all-pruned outputs p_ret_1.
    let upd2 = explain(
        "update p_ret set b = $2 where a = $1 returning *",
        vec![
            (pgarbor_types::Datum::Int4(2), pgarbor_types::TypeId::INT4),
            (pgarbor_types::Datum::Text("x".into()), pgarbor_types::TypeId::TEXT),
        ],
        true,
        &|_| {},
    );
    assert!(upd2.contains("Output: p_ret_1.a, p_ret_1.b"), "upd2:\n{upd2}");
    assert!(upd2.contains("Update on public.p_ret_2\n"), "upd2:\n{upd2}");
    assert!(upd2.contains("Seq Scan on public.p_ret_2\n"), "upd2:\n{upd2}");

    let upd3 = explain(
        "update p_ret set b = $2 where a = $1 returning *",
        vec![
            (pgarbor_types::Datum::Int4(3), pgarbor_types::TypeId::INT4),
            (pgarbor_types::Datum::Text("x".into()), pgarbor_types::TypeId::TEXT),
        ],
        true,
        &|_| {},
    );
    assert!(upd3.contains("Output: p_ret_1.a, p_ret_1.b"), "upd3:\n{upd3}");
    assert!(upd3.contains("Subplans Removed: 2"), "upd3:\n{upd3}");

    // 3. UNION ALL of WindowAgg arms keeps Subquery Scan on "*SELECT* 1_1" and "*SELECT* 2".
    let win_u = explain(
        "select min(a) over (partition by a order by a) from w_t union all select min(a) over (partition by a order by a) from w_t",
        Vec::new(),
        true,
        &|_| {},
    );
    assert!(win_u.contains("Subquery Scan on \"*SELECT* 1_1\""), "win_u:\n{win_u}");
    assert!(win_u.contains("Output: \"*SELECT* 1_1\".min"), "win_u:\n{win_u}");
    assert!(win_u.contains("Subquery Scan on \"*SELECT* 2\""), "win_u:\n{win_u}");
    assert!(win_u.contains("Output: \"*SELECT* 2\".min"), "win_u:\n{win_u}");
}

#[test]
fn wave14_14b_subplan_id_order_and_rtable_parent_order() {
    use crate::context::{PlanContext, PlanOptions};
    use crate::explain_fmt::{render, ExplainSession};
    use crate::inherit::AppendRel;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{ExplainFormat, ExplainOptions};

    // 1. rtable_explain_order keeps original RTEs first, then children ordered by topmost parent
    // (so OLD child rt=4 of parent rt=1 precedes UPDATE target child rt=3 of parent rt=2,
    // while pagg_tab_ml single-tree children keep their exact relative order).
    let mut append_rels = std::collections::BTreeMap::new();
    append_rels.insert((0, 3), AppendRel { parent: 2, table: 100 });
    append_rels.insert((0, 4), AppendRel { parent: 1, table: 100 });
    let entries: std::collections::BTreeSet<u32> = [2, 3, 4].into_iter().collect();
    assert_eq!(super::rtable_explain_order(&append_rels, 0, &entries), vec![2, 4, 3]);

    // 2. merge:1844 drains reachable subplans in ascending sub_id order so InitPlan 2 claims r_1
    // ahead of SubPlan 4's r_2.
    let (mut kv, mut env) = testing::bootstrapped().expect("bootstrapped");
    for ddl in [
        "create table src (a int, b int, c int, d int)",
        "create table tgt (a int, b int, c int, d int)",
        "create table ref (ab int, cd int)",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("ddl");
        env = next;
    }
    let sql = "merge into tgt t \
        using (select *, (select count(*) from ref r where r.ab = s.a + s.b and r.cd = s.c - s.d) cnt from src s) s \
        on t.a = s.a and t.b < s.cnt \
        when matched and t.c > s.cnt then update set (b, c) = (select s.b, s.cnt)";
    let raw = pgarbor_sql::parse_one(sql).expect("parse");
    let bctx = pgarbor_sql::BindContext {
        env: &env,
        session: pgarbor_sql::BindSession { database: "postgres".into() },
        io_config: pgarbor_types::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { for_explain: true, verbose: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let plan = crate::plan(&bound.statement, &ctx).expect("plan");
    let opts = ExplainOptions {
        format: ExplainFormat::Text,
        costs: false,
        verbose: true,
        ..ExplainOptions::default()
    };
    let text = render(&plan, &opts, &ExplainSession::default()).expect("render").join("\n");
    let sp4_pos = text.find("SubPlan 4").expect("SubPlan 4");
    let ip2_pos = text.find("InitPlan 2").expect("InitPlan 2");
    assert!(text[sp4_pos..ip2_pos].contains("Seq Scan on public.ref r_2"), "merge:1844 SubPlan 4:\n{text}");
    assert!(text[ip2_pos..].contains("Seq Scan on public.ref r_1"), "merge:1844 InitPlan 2:\n{text}");
}
