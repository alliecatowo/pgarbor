//! Integration-style EXPLAIN shape and parity tests (part B).

use super::dml_join::dml_child_cols;
use super::tests_a::{render_explain, tref};
use super::*;
use crate::plan::{HashJoinNode, JoinType, SeqScan, TableRef};
use pgarbor_types::TypeId;

#[test]
fn wave9_9f_explain_shapes() {
    let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    for ddl in [
        "create table i8t (q1 int8, q2 int8)",
        "create table i4t (f1 int4)",
        "create table prt_a (a int4, b int4, c text)",
        "create table prt_b (a int4, b int4, c text)",
        "create table graph0 (f int4, t int4, label text)",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("create");
        env = next;
    }
    // groupingsets:572
    let gs = render_explain(
        &env,
        "select * from (select 1 as x, q1, sum(q2) from i8t i1 group by grouping sets(1, 2)) ss where x = 1 and q1 = 123",
        true,
        |o| {
            o.enable_hashagg = false;
        },
    );
    // partition_join:1401-1510 style Merge Cond + Sort Key
    let mj = render_explain(
        &env,
        "select t1.a from prt_a t1 join prt_b t2 on t2.b = (t1.a + t1.b) / 2",
        false,
        |o| {
            o.enable_hashjoin = false;
            o.enable_nestloop = false;
        },
    );
    // with:814,824,925,934
    let w1 = render_explain(
        &env,
        "with recursive search_graph(f, t, label) as (select * from graph0 g union all select g.* from graph0 g, search_graph sg where g.f = sg.t) search breadth first by f, t set seq select * from search_graph order by seq",
        true,
        |_| {},
    );
    let w2 = render_explain(
        &env,
        "with recursive test as (select 1 as x union all select x + 1 from test) search breadth first by x set y select * from test limit 5",
        true,
        |_| {},
    );
    // subselect:1623
    let ss = render_explain(
        &env,
        "select * from i4t i4, lateral (select i4.f1 > 1 as b, 1 as id from (select random() order by 1) as t1 union all select true as b, 2 as id) as t2 where b and f1 >= 0",
        true,
        |_| {},
    );
    assert!(gs.contains("Output: (1), i1.q1, sum(i1.q2)"), "gs:\n{gs}");
    assert!(gs.contains("Output: (1), i1.q1, i1.q2"), "gs:\n{gs}");
    assert!(gs.contains("Output: 1, i1.q1, i1.q2"), "gs:\n{gs}");
    assert!(mj.contains("Sort Key: (((t1.a + t1.b) / 2))"), "mj:\n{mj}");
    assert!(mj.contains("Merge Cond: ((((t1.a + t1.b) / 2)) = t2.b)") || mj.contains("Merge Cond: (t2.b = (((t1.a + t1.b) / 2)))"), "mj:\n{mj}");
    assert!(w1.contains("ROW(int8inc((sg.seq).\"*DEPTH*\"), g_1.f, g_1.t)"), "w1:\n{w1}");
    assert!(w2.contains("ROW(int8inc((test_1.y).\"*DEPTH*\"), (test_1.x + 1))"), "w2:\n{w2}");
    assert!(ss.contains("Output: i4.f1, ((i4.f1 > 1)), (1)"), "ss:\n{ss}");
}

#[test]
fn wave12_12e_explain_parity() {
    let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    for ddl in [
        "create table int8_tbl(q1 int8, q2 int8)",
        "create table parted_tab (a int, b char) partition by list (a)",
        "create table parted_tab_part1 partition of parted_tab for values in (1)",
        "create table matest0 (id int primary key, name text)",
        "create table matest1 (id int primary key) inherits (matest0)",
        "create table matest2 (id int primary key) inherits (matest0)",
        "create table matest3 (id int primary key) inherits (matest0)",
        "create index matest0i on matest0 ((1 - id))",
        "create index matest1i on matest1 ((1 - id))",
        "create index matest3i on matest3 ((1 - id))",
        "create table int4_tbl (f1 int)",
        "create table inhpar (f1 int, f2 text) partition by range (f1)",
        "create table inhcld1 partition of inhpar for values from (1) to (5)",
        "create table inhcld2 partition of inhpar for values from (5) to (100)",
        "create table part_abc (a int, b text, c bool) partition by list (a)",
        "create table part_abc_1 partition of part_abc for values in (1)",
        "create table part_abc_2 partition of part_abc for values in (2)",
        "create table tenk1_12e (two int, tenthous int)",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("ddl");
        env = next;
    }
    let render = |sql: &str, verbose: bool, costs: bool, params: Vec<pgarbor_types::TypeId>, f: &dyn Fn(&mut crate::context::PlanOptions)| {
        let raw = pgarbor_sql::parse_one(sql).expect("parse");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: params.clone(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind");
        let mut opts = crate::context::PlanOptions { for_explain: true, verbose, ..Default::default() };
        f(&mut opts);
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: params,
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::plan(&bound.statement, &ctx).expect("plan");
        let exp_opts = pgarbor_sql::ir::ExplainOptions { verbose, costs, ..Default::default() };
        crate::explain_fmt::render(&plan, &exp_opts, &crate::explain_fmt::ExplainSession::default())
            .expect("render")
            .join("\n")
    };

    // with:2950: inner CTE t_cte attaches under Seq Scan on int8_tbl i8, not Subquery Scan on ss.
    let with_plan = render(
        "SELECT q1 FROM (WITH t_cte AS MATERIALIZED (SELECT * FROM int8_tbl t) SELECT q1, (SELECT q2 FROM t_cte WHERE t_cte.q1 = i8.q1) AS t_sub FROM int8_tbl i8) ss",
        true,
        false,
        vec![],
        &|_| {},
    );
    assert_eq!(
        with_plan,
        [
            "Subquery Scan on ss",
            "  Output: ss.q1",
            "  ->  Seq Scan on public.int8_tbl i8",
            "        Output: i8.q1, NULL::bigint",
            "        CTE t_cte",
            "          ->  Seq Scan on public.int8_tbl t",
            "                Output: t.q1, t.q2",
        ]
        .join("\n"),
        "with:2950:\n{with_plan}"
    );

    // inherit:698: dummy Result width is 10 (assigned int4 + ctid), not 18.
    let dummy_upd = render("UPDATE parted_tab SET a = 2 WHERE false", false, true, vec![], &|_| {});
    assert!(dummy_upd.contains("->  Result  (cost=0.00..0.00 rows=0 width=10)"), "inherit:698:\n{dummy_upd}");

    // inherit:1752: root Result shows (InitPlan 1).col1 and inner Result shows ((1 - matest0.id)).
    let minmax = render("SELECT min(1 - id) FROM matest0", true, false, vec![], &|o| {
        o.enable_seqscan = false;
    });
    assert!(minmax.contains("Result\n  Output: (InitPlan 1).col1"), "inherit:1752 root:\n{minmax}");
    assert!(minmax.contains("->  Result\n                Output: ((1 - matest0.id))"), "inherit:1752 inner:\n{minmax}");

    // inherit:2088: both partitions keep (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1)
    // without trailing f1/f2 extras, and SubPlan 1 args reference i_1.
    let inh_upd = render(
        "UPDATE inhpar i SET (f1, f2) = (SELECT i.f1, i.f2 || '-' FROM int4_tbl LIMIT 1)",
        true,
        false,
        vec![],
        &|_| {},
    );
    assert!(
        inh_upd.contains("Output: (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1), i_1.tableoid, i_1.ctid\n"),
        "inherit:2088 child 1:\n{inh_upd}"
    );
    assert!(
        inh_upd.contains("Output: (SubPlan 1).col1, (SubPlan 1).col2, (rescan SubPlan 1), i_2.tableoid, i_2.ctid"),
        "inherit:2088 child 2:\n{inh_upd}"
    );
    assert!(inh_upd.contains("Output: (i_1.f1), ((i_1.f2 || '-'::text))"), "inherit:2088 SubPlan 1:\n{inh_upd}");

    // join:2561: outer-join identity 3 yields ((t1 LJ t2) LJ t3) LJ t4 with Filter: (f1 > 1) on t2.
    let join_plan = render(
        "SELECT * FROM int4_tbl t1 LEFT JOIN (int4_tbl t2 LEFT JOIN int4_tbl t3 ON t2.f1 > 0) ON t2.f1 > 1 LEFT JOIN int4_tbl t4 ON t2.f1 > 2 AND t3.f1 > 3 WHERE t1.f1 = COALESCE(t2.f1, 1)",
        false,
        false,
        vec![],
        &|_| {},
    );
    let p_t1 = join_plan.find("Seq Scan on int4_tbl t1").expect("t1");
    let p_t2 = join_plan.find("Seq Scan on int4_tbl t2").expect("t2");
    let p_t3 = join_plan.find("Seq Scan on int4_tbl t3").expect("t3");
    let p_t4 = join_plan.find("Seq Scan on int4_tbl t4").expect("t4");
    assert!(p_t1 < p_t2 && p_t2 < p_t3 && p_t3 < p_t4, "join:2561 order:\n{join_plan}");
    assert!(join_plan.contains("Join Filter: (t2.f1 > 0)"), "join:2561:\n{join_plan}");
    assert!(join_plan.contains("Filter: (f1 > 1)"), "join:2561:\n{join_plan}");

    // partition_prune:4746,4765: parameter $2 stays in each partition scan's Output:.
    let part_upd = render(
        "UPDATE part_abc SET b = $2 WHERE a = $1 AND b <> 'a' RETURNING *",
        true,
        false,
        vec![TypeId::INT4, TypeId::TEXT],
        &|_| {},
    );
    assert!(part_upd.contains("Output: $2, part_abc_1.tableoid, part_abc_1.ctid"), "part_upd 1:\n{part_upd}");
    assert!(part_upd.contains("Output: $2, part_abc_2.tableoid, part_abc_2.ctid"), "part_upd 2:\n{part_upd}");
}

#[test]
fn wave12_12e_drops_junk_includes_project_set() {
    use crate::plan::{OutCol, ProjectSetNode};
    let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let scan = PlanNode::new(
        NodeKind::SeqScan(SeqScan {
            table: tref("tenk1", "tenk1"),
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![true, true],
            sample: None,
            tid: None,
        }),
        vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
    );
    let mut ps = PlanNode::new(
        NodeKind::ProjectSet(Box::new(ProjectSetNode { input: scan, exprs: vec![two.clone(), tenthous.clone()] })),
        vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
    );
    ps.vars = vec![two.clone(), tenthous];
    let mut top = PlanNode::new(
        NodeKind::Project(Box::new(ProjectNode::new(ps, vec![BoundExpr::input_ref(0, TypeId::INT4)]))),
        vec![OutCol { name: "two".into(), ty: TypeId::INT4 }],
    );
    top.vars = vec![two];
    assert!(drops_junk(&top), "Project dropping resjunk off ProjectSet must be recognized by drops_junk");
}

#[test]
fn wave12_12e_show_gather_merge_sort_result_inserts_result_and_orders_output() {
    use crate::plan::{GatherNode, OutCol, ProjectSetNode, SortKeySpec, SortNode};
    let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let cols = vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }];
    let mut scan = PlanNode::new(
        NodeKind::SeqScan(SeqScan {
            table: tref("tenk1", "tenk1"),
            filter: None,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![true, true],
            sample: None,
            tid: None,
        }),
        cols.clone(),
    );
    scan.vars = vec![two.clone(), tenthous.clone()];
    let sort_key = SortKeySpec { expr: tenthous.clone(), descending: false, nulls_first: false, collation: 0, using_op: None };
    let mut sort = PlanNode::new(
        NodeKind::Sort(Box::new(SortNode { input: scan, keys: vec![sort_key.clone()], limit: None, presorted: 0 })),
        cols.clone(),
    );
    sort.vars = vec![two.clone(), tenthous.clone()];
    let mut gather = PlanNode::new(
        NodeKind::Gather(Box::new(GatherNode {
            input: sort,
            workers: 4,
            single_copy: false,
            merge: vec![sort_key],
            hidden: false,
            serial: Vec::new(),
            append_aware: false,
        })),
        cols.clone(),
    );
    gather.vars = vec![two.clone(), tenthous.clone()];
    let mut ps = PlanNode::new(
        NodeKind::ProjectSet(Box::new(ProjectSetNode { input: gather, exprs: vec![two.clone(), tenthous.clone()] })),
        cols,
    );
    ps.vars = vec![two, tenthous];
    show_gather_merge_sort_result(&mut ps);
    let NodeKind::ProjectSet(ps_n) = &ps.kind else { panic!("expected ProjectSet") };
    let NodeKind::Gather(g_n) = &ps_n.input.kind else { panic!("expected Gather") };
    assert!(matches!(&g_n.input.kind, NodeKind::Project(p) if p.shown == Some(ShownProject::Result)), "expected Result between Gather Merge and Sort");
}

#[test]
fn wave12_12e_dml_join_output_orders_non_target_rowids_and_keeps_child_keys() {
    use crate::plan::OutCol;
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions { for_explain: true, verbose: true, ..Default::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let foo1_f2 = BoundExpr::column(0, 1, 2, TypeId::TEXT);
    let foo1_oid = BoundExpr::column(0, 1, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID);
    let foo1_ctid = BoundExpr::column(0, 1, crate::planner::ROWID_ATTNUM, TypeId::TID);
    let joinme_f2j = BoundExpr::column(0, 2, 1, TypeId::TEXT);
    let joinme_ctid = BoundExpr::column(0, 2, crate::planner::ROWID_ATTNUM, TypeId::TID);
    let eq_op = pgarbor_sql::ir::OpRef {
        op: 98,
        proc: 67,
        name: "=".into(),
        volatility: pgarbor_types::catalog_data::Volatility::Immutable,
        strict: true,
        collation: 100,
    };
    let mut s_j = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table: tref("joinme", "joinme_1"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true], sample: None, tid: None }),
        vec![OutCol { name: "f2j".into(), ty: TypeId::TEXT }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
    );
    s_j.vars = vec![joinme_f2j.clone(), joinme_ctid.clone()];
    let mut s_f = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table: tref("foo", "foo_1"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true], sample: None, tid: None }),
        vec![OutCol { name: "f2".into(), ty: TypeId::TEXT }, OutCol { name: "tableoid".into(), ty: TypeId::OID }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
    );
    s_f.vars = vec![foo1_f2.clone(), foo1_oid.clone(), foo1_ctid.clone()];
    let mut hj = PlanNode::new(
        NodeKind::HashJoin(Box::new(HashJoinNode {
            join_type: JoinType::Inner,
            inner_unique: false,
            outer: s_j,
            inner: s_f,
            outer_keys: vec![joinme_f2j.clone()],
            inner_keys: vec![foo1_f2.clone()],
            eq_ops: vec![eq_op],
            qual: None,
            parallel: false,
        })),
        vec![
            OutCol { name: "f2j".into(), ty: TypeId::TEXT },
            OutCol { name: "ctid".into(), ty: TypeId::TID },
            OutCol { name: "f2".into(), ty: TypeId::TEXT },
            OutCol { name: "tableoid".into(), ty: TypeId::OID },
            OutCol { name: "ctid".into(), ty: TypeId::TID },
        ],
    );
    hj.vars = vec![joinme_f2j.clone(), joinme_ctid.clone(), foo1_f2.clone(), foo1_oid.clone(), foo1_ctid.clone()];
    let cols = dml_child_cols(&st, &hj, &[foo1_f2, foo1_oid, foo1_ctid, joinme_ctid], Some(1));
    assert!(cols.contains(&joinme_f2j), "dml_child_cols must keep child HashJoin's own Hash Cond key: {cols:?}");
}

#[test]
fn wave10_10f_explain_shapes() {
    let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    for ddl in [
        "create table base_tbl (id int primary key, data text, deleted boolean)",
        "create table matest0 (id int primary key, name text)",
        "create table matest1 (id int primary key) inherits (matest0)",
        "create table matest2 (id int primary key) inherits (matest0)",
        "create index matest0i on matest0 ((1 - id))",
        "create index matest1i on matest1 ((1 - id))",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("ddl");
        env = next;
    }
    // inherit:1667 (Sort -> Result -> Append with single parens on Result)
    let sort_app = render_explain(&env, "select * from matest0 order by 1 - id", true, |o| {
        o.enable_indexscan = false;
    });
    assert!(sort_app.contains("Output: matest0.id, matest0.name, ((1 - matest0.id))"), "sort_app:\n{sort_app}");
    assert!(sort_app.contains("->  Result\n        Output: matest0.id, matest0.name, (1 - matest0.id)"), "sort_app:\n{sort_app}");

    // inherit:1722 (Merge Append resjunk sort expr on child scans and Sort)
    let merge_app = render_explain(&env, "select * from matest0 order by 1 - id", true, |o| {
        o.enable_seqscan = false;
        o.parallel.append = false;
    });
    assert!(merge_app.contains("Output: matest0_1.id, matest0_1.name, (1 - matest0_1.id)"), "merge_app:\n{merge_app}");
    assert!(merge_app.contains("Output: matest0_2.id, matest0_2.name, (1 - matest0_2.id)"), "merge_app:\n{merge_app}");
    assert!(merge_app.contains("Output: matest0_3.id, matest0_3.name, ((1 - matest0_3.id))"), "merge_app:\n{merge_app}");
    assert!(merge_app.contains("Output: matest0_3.id, matest0_3.name, (1 - matest0_3.id)"), "merge_app:\n{merge_app}");

    // updatable_views:3280/3327 style inherited UPDATE output
    let upd_const = render_explain(&env, "update matest0 set name = 'x' where id = 1", true, |_| {});
    assert!(upd_const.contains("Output: 'x'::text, matest0.tableoid, matest0.ctid"), "upd_const:\n{upd_const}");
    assert!(upd_const.contains("Output: matest0_1.tableoid, matest0_1.ctid"), "upd_const:\n{upd_const}");
    assert!(upd_const.contains("Output: matest0_2.tableoid, matest0_2.ctid"), "upd_const:\n{upd_const}");

    // inherit:1793: Result -> Merge Append without appending parent (1 - t2.id) to t2.
    let ma1793_leaf = render_explain(
        &env,
        "select 1 - id as c from (select id from matest1 t1 union all select id * 2 from matest1 t2) ss order by c",
        true,
        |_| {},
    );
    let expected_1793 = [
        "Result",
        "  Output: ((1 - t1.id))",
        "  ->  Merge Append",
        "        Sort Key: ((1 - t1.id))",
        "        ->  Index Scan using matest1i on public.matest1 t1",
        "              Output: t1.id, (1 - t1.id)",
        "        ->  Sort",
        "              Output: ((t2.id * 2)), ((1 - (t2.id * 2)))",
        "              Sort Key: ((1 - (t2.id * 2)))",
        "              ->  Seq Scan on public.matest1 t2",
        "                    Output: (t2.id * 2), (1 - (t2.id * 2))",
    ]
    .join("\n");
    assert_eq!(ma1793_leaf, expected_1793, "inherit:1793 leaf:\n{ma1793_leaf}");
    assert!(!upd_const.contains("ROW("), "upd_const:\n{upd_const}");
}

#[test]
fn wave11_11d_explain_shapes() {
    let (mut kv, mut env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    for ddl in [
        "create table int8_tbl (q1 int8, q2 int8)",
        "create table gstest5 (id integer primary key, v integer)",
        "create table pagg_tab1 (x int, y int) partition by range (x)",
        "create table pagg_tab1_p1 partition of pagg_tab1 for values from (0) to (10)",
        "create table pagg_tab1_p2 partition of pagg_tab1 for values from (10) to (20)",
        "create table m (k int, v text)",
        "create table a_star (class char, a int, aa int)",
        "create table b_star (b text) inherits (a_star)",
    ] {
        let raw = pgarbor_sql::parse_one(ddl).expect("parse ddl");
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx).expect("bind ddl");
        let (_, next) = pgarbor_catalog::testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            pgarbor_sql::ir::BoundStatement::CreateIndex(s) => t.create_index(s).map(|_| ()),
            _ => Ok(()),
        })
        .expect("ddl");
        env = next;
    }

    // groupingsets:599 & 632 (resjunk SubPlan group key + SubPlan arg column)
    let gs599 = render_explain(
        &env,
        "select grouping(ss.x) from int8_tbl i1 cross join lateral (select (select i1.q1) as x) ss group by ss.x",
        true,
        |o| o.enable_hashagg = false,
    );
    assert!(gs599.contains("Output: GROUPING((SubPlan 1)), ((SubPlan 2))"), "gs599:\n{gs599}");
    assert!(gs599.contains("Group Key: ((SubPlan 2))"), "gs599:\n{gs599}");
    assert!(gs599.contains("Output: ((SubPlan 2)), i1.q1"), "gs599:\n{gs599}");
    assert!(gs599.contains("Output: (SubPlan 2), i1.q1"), "gs599:\n{gs599}");

    let gs632 = render_explain(
        &env,
        "select (select grouping(ss.x)) from int8_tbl i1 cross join lateral (select (select i1.q1) as x) ss group by ss.x",
        true,
        |o| o.enable_hashagg = false,
    );
    assert!(gs632.contains("Output: (SubPlan 2), ((SubPlan 3))"), "gs632:\n{gs632}");
    assert!(gs632.contains("Group Key: ((SubPlan 3))"), "gs632:\n{gs632}");

    // groupingsets:2363 (GroupAggregate instead of HashAggregate)
    let gs2363 = render_explain(
        &env,
        "select (select grouping(v1)) from (values ((select 1))) v(v1) group by v1",
        false,
        |_| {},
    );
    assert!(gs2363.starts_with("GroupAggregate\n"), "gs2363:\n{gs2363}");
    assert!(!gs2363.contains("Group Key:"), "gs2363:\n{gs2363}");

    // groupingsets:2396 (GROUPING(SubPlan 1) and GROUPING(SubPlan 2) stay distinct)
    let gs2396 = render_explain(
        &env,
        "select grouping((select t1.v from gstest5 t2 where id = t1.id)), \
         (select t1.v from gstest5 t2 where id = t1.id) as s \
         from gstest5 t1 group by grouping sets(v, s) \
         order by case when grouping((select t1.v from gstest5 t2 where id = t1.id)) = 0 \
         then (select t1.v from gstest5 t2 where id = t1.id) else null end nulls first",
        true,
        |_| {},
    );
    assert!(gs2396.contains("GROUPING((SubPlan 1))"), "gs2396:\n{gs2396}");
    assert!(gs2396.contains("GROUPING((SubPlan 2))"), "gs2396:\n{gs2396}");
    assert!(gs2396.contains("Hash Key: (SubPlan 3)"), "gs2396:\n{gs2396}");

    // partition_aggregate:490 (live partitioned whole-row cast vs pruned dummy Result)
    let pagg_live = render_explain(&env, "select count(t1) from pagg_tab1 t1", true, |_| {});
    assert!(pagg_live.contains("count(((t1.*)::pagg_tab1))"), "pagg_live:\n{pagg_live}");
    let pagg_pruned = render_explain(&env, "select count(t1) from pagg_tab1 t1 where t1.x = 100", true, |_| {});
    assert!(pagg_pruned.contains("Output: count(t1.*)"), "pagg_pruned:\n{pagg_pruned}");
    assert!(!pagg_pruned.contains("::pagg_tab1"), "pagg_pruned:\n{pagg_pruned}");

    // with:3241 (non-table MERGE source keeps o.k, o.v, o.*)
    let w3241 = render_explain(
        &env,
        "with cte_basic as materialized (select 1 a, 'cte_basic val' b) \
         merge into m using (select 0 k, 'merge source SubPlan' v offset 0) o on m.k = o.k \
         when matched then update set v = (select b || ' merge update' from cte_basic where a = m.k limit 1) \
         when not matched then insert values (o.k, o.v)",
        true,
        |_| {},
    );
    assert!(w3241.contains("Output: m.ctid, o.k, o.v, o.*"), "w3241:\n{w3241}");
    assert!(w3241.contains("Output: o.k, o.v, o.*"), "w3241:\n{w3241}");

    // with:3334 (CTE MERGE source keeps merge_source_cte.*)
    let w3334 = render_explain(
        &env,
        "with merge_source_cte as materialized (select 15 a, 'merge_source_cte val' b) \
         merge into m using (select * from merge_source_cte) o on m.k = o.a \
         when matched then update set v = (select b || merge_source_cte.*::text || ' merge update' from merge_source_cte where a = 15) \
         when not matched then insert values (o.a, o.b || (select merge_source_cte.*::text || ' merge insert' from merge_source_cte))",
        true,
        |_| {},
    );
    assert!(w3334.contains("Output: m.ctid, merge_source_cte.a, merge_source_cte.b, merge_source_cte.*"), "w3334:\n{w3334}");
    assert!(w3334.contains("Output: merge_source_cte.a, merge_source_cte.b, merge_source_cte.*"), "w3334:\n{w3334}");

    // with:3622 (DELETE ... USING wcte carries wcte.* and inheritance child column order)
    let w3622 = render_explain(
        &env,
        "with wcte as (insert into int8_tbl values (42, 47) returning q2) \
         delete from a_star using wcte where aa = q2",
        true,
        |_| {},
    );
    assert!(w3622.contains("Output: wcte.*, a_star.tableoid, a_star.ctid"), "w3622:\n{w3622}");
    assert!(w3622.contains("Output: a_star_1.aa, a_star_1.tableoid, a_star_1.ctid"), "w3622:\n{w3622}");
    assert!(w3622.contains("Output: wcte.*, wcte.q2"), "w3622:\n{w3622}");
}

#[test]
fn wave14_14b_dml_child_cols_places_hash_key_before_non_target_tableoid() {
    use crate::plan::OutCol;
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::context::PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: crate::context::PlanOptions { for_explain: true, verbose: true, ..Default::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let st = PlannerState::new(&ctx);
    let tref = |name: &str, alias: &str| TableRef {
        check_as: None, select_cols: Vec::new(), select_acl: None, oid: 100, schema: "pg_temp".into(),
        name: name.into(), alias: alias.into(), ncols: 4, col_types: vec![TypeId::INT4, TypeId::TEXT, TypeId::INT4, TypeId::INT8],
    };
    let j_ctid = BoundExpr::column(0, 2, crate::planner::ROWID_ATTNUM, TypeId::TID);
    let j_other = BoundExpr::column(0, 2, 2, TypeId::INT4);
    let j_f2j = BoundExpr::column(0, 2, 1, TypeId::TEXT);
    let f2_f1 = BoundExpr::column(0, 3, 1, TypeId::INT4);
    let f2_f3 = BoundExpr::column(0, 3, 3, TypeId::INT4);
    let f2_ctid = BoundExpr::column(0, 3, crate::planner::ROWID_ATTNUM, TypeId::TID);
    let f2_f2 = BoundExpr::column(0, 3, 2, TypeId::TEXT);
    let f2_oid = BoundExpr::column(0, 3, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID);
    let eq_op = pgarbor_sql::ir::OpRef { op: 98, proc: 67, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 100 };
    let mut s_j = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table: tref("joinme", "joinme"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true, true], sample: None, tid: None }),
        vec![OutCol { name: "f2j".into(), ty: TypeId::TEXT }, OutCol { name: "other".into(), ty: TypeId::INT4 }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
    );
    s_j.vars = vec![j_f2j.clone(), j_other.clone(), j_ctid.clone()];
    let mut s_f = PlanNode::new(
        NodeKind::SeqScan(SeqScan { table: tref("foo", "foo_2"), filter: None, with_rowid: true, system: Vec::new(), needed: vec![true; 4], sample: None, tid: None }),
        vec![OutCol { name: "f1".into(), ty: TypeId::INT4 }, OutCol { name: "f2".into(), ty: TypeId::TEXT }, OutCol { name: "f3".into(), ty: TypeId::INT4 }, OutCol { name: "tableoid".into(), ty: TypeId::OID }, OutCol { name: "ctid".into(), ty: TypeId::TID }],
    );
    s_f.vars = vec![f2_f1.clone(), f2_f2.clone(), f2_f3.clone(), f2_oid.clone(), f2_ctid.clone()];
    let mut hj = PlanNode::new(
        NodeKind::HashJoin(Box::new(HashJoinNode {
            join_type: JoinType::Inner,
            inner_unique: false,
            outer: s_j,
            inner: s_f,
            outer_keys: vec![j_f2j.clone()],
            inner_keys: vec![f2_f2.clone()],
            eq_ops: vec![eq_op],
            qual: None,
            parallel: false,
        })),
        Vec::new(),
    );
    hj.vars = vec![j_ctid.clone(), j_other.clone(), j_f2j.clone(), f2_f1.clone(), f2_f3.clone(), f2_ctid.clone(), f2_f2.clone(), f2_oid.clone()];
    let cols = dml_child_cols(
        &st,
        &hj,
        &[j_ctid.clone(), j_other.clone(), j_f2j.clone(), f2_f1.clone(), f2_f3.clone(), f2_ctid.clone(), f2_oid.clone()],
        Some(1),
    );
    assert_eq!(cols, vec![j_ctid, j_other, j_f2j, f2_f1, f2_f3, f2_ctid, f2_f2, f2_oid]);
}
