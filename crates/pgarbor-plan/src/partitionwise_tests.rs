use super::*;
use crate::logical::{LogicalJoin, ScanSource};
use pgarbor_types::TypeId;

fn dummy_scan(rt: u32) -> LogicalPlan {
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: rt,
            source: ScanSource::Table {
                table: TableRef {
                    oid: rt,
                    schema: "public".into(),
                    name: format!("t{rt}"),
                    alias: format!("t{rt}"),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                is_virtual: false,
            },
            quals: Vec::new(),
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![rt],
        level: 0,
    }
}

fn eq_const(rt: u32, val: i32) -> BoundExpr {
    use pgarbor_sql::ir::{OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;
    BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 },
            args: vec![BoundExpr::column(0, rt, 1, TypeId::INT4), BoundExpr::constant(pgarbor_types::Datum::Int4(val), TypeId::INT4)],
        })),
        TypeId::BOOL,
    )
}

#[test]
fn tables_collects_single_rel_quals_for_semi_and_right_semi() {
    for join_type in [JoinType::Semi, JoinType::RightSemi, JoinType::Full] {
        let lp = LogicalPlan {
            node: LogicalNode::Join(Box::new(LogicalJoin {
                join_type,
                left: dummy_scan(1),
                right: dummy_scan(2),
                quals: vec![eq_const(1, 7), eq_const(2, 9)],
                lateral: false,
                above: None,
                from_list: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        };
        let mut found = Vec::new();
        assert!(tables(&lp, 0, false, &[], &mut found));
        assert_eq!(found.len(), 2);
        let expected = if join_type == JoinType::Full { 0 } else { 1 };
        assert_eq!(found[0].3.len(), expected, "join_type={join_type:?} left");
        assert_eq!(found[1].3.len(), expected, "join_type={join_type:?} right");
    }
}

#[test]
fn tables_accepts_sample_scan_without_subquery() {
    use pgarbor_sql::ir::{SampleMethod, TableSample};
    let sample = TableSample {
        method: SampleMethod::System,
        percent: BoundExpr::column(0, 1, 1, TypeId::INT4),
        repeatable: Some(BoundExpr::column(0, 1, 2, TypeId::INT4)),
    };
    let mut right = dummy_scan(2);
    let table = match &mut right.node {
        LogicalNode::Scan(s) => {
            let ScanSource::Table { table, .. } = s.source.clone() else { unreachable!() };
            s.source = ScanSource::Sample { table: table.clone(), sample: Box::new(sample) };
            table
        }
        _ => unreachable!(),
    };
    let _ = table;
    let lp = LogicalPlan {
        node: LogicalNode::Join(Box::new(LogicalJoin {
            join_type: JoinType::Inner,
            left: dummy_scan(1),
            right,
            quals: vec![eq_const(2, 7)],
            lateral: true,
            above: None,
            from_list: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1, 2],
        level: 0,
    };
    let mut found = Vec::new();
    assert!(tables(&lp, 0, false, &[], &mut found));
    assert_eq!(found.len(), 2);
}

#[test]
fn full_join_group_by_emits_partial_partitionwise_group() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{
        ColumnSpec, CreateTableExtra, CreateTableSpec, IndexKeySpec, IndexSpec,
        PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec,
    };
    use pgarbor_catalog::model::common::StoredExpr;
    use pgarbor_catalog::model::index::IndexMethod;
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::partition::{BoundPositions, PartitionBound, RangeValue};
    use pgarbor_catalog::testing;

    let (mut kv, env) = testing::bootstrapped()?;
    let make_part = |kv: &mut _, env: &pgarbor_catalog::CatalogEnv, name: &str, key_spec: PartitionKeySpec, cols: Vec<ColumnSpec>, ranges: &[(&str, &str, &str, f32)], idx_col: Option<&str>, idx_expr: Option<&str>| -> Result<pgarbor_catalog::CatalogEnv> {
        let (_, env) = testing::run(kv, env, |t| {
            t.create_table(&CreateTableSpec {
                namespace: 2200,
                name: name.into(),
                owner: 10,
                kind: RelKind::PartitionedTable,
                persistence: Persistence::Permanent,
                columns: cols.clone(),
                constraints: Vec::new(),
                options: Vec::new(),
                if_not_exists: false,
                inherits: Vec::new(),
                extra: CreateTableExtra { partition_key: Some(key_spec), ..CreateTableExtra::default() },
            })
            .map(|_| ())
        })?;
        let parent_oid = env.snapshot().user_relations().find(|r| r.name == name).expect("parent").oid;
        let (_, env) = testing::run(kv, &env, |t| {
            for (pname, lo, hi, rows) in ranges {
                let created = t.create_table(&CreateTableSpec {
                    namespace: 2200,
                    name: (*pname).into(),
                    owner: 10,
                    kind: RelKind::Table,
                    persistence: Persistence::Permanent,
                    columns: cols.clone(),
                    constraints: Vec::new(),
                    options: Vec::new(),
                    if_not_exists: false,
                    inherits: Vec::new(),
                    extra: CreateTableExtra {
                        partition_of: Some(PartitionOfSpec {
                            parent: parent_oid,
                            bound: PartitionBound::Range {
                                lower: vec![RangeValue::Value((*lo).into())],
                                upper: vec![RangeValue::Value((*hi).into())],
                            },
                            positions: BoundPositions::default(),
                        }),
                        ..CreateTableExtra::default()
                    },
                })?;
                let p_oid = created.expect("part").table;
                t.update_stats(p_oid, |s| {
                    s.pages = 1;
                    s.tuples = *rows;
                })?;
                if let Some(col) = idx_col {
                    let key = if let Some(expr) = idx_expr {
                        IndexKeySpec {
                            column: None,
                            expr: Some(StoredExpr::new(expr)),
                            expr_func_name: None,
                            expr_type: Some(TypeId::INT4),
                            opclass: None,
                            opclass_options: Vec::new(),
                            collation: None,
                            expr_collation: 0,
                            descending: false,
                            sort_written: false,
                            nulls_first: None,
                        }
                    } else {
                        IndexKeySpec {
                            column: Some(col.into()),
                            expr: None,
                            expr_func_name: None,
                            expr_type: None,
                            opclass: None,
                            opclass_options: Vec::new(),
                            collation: None,
                            expr_collation: 0,
                            descending: false,
                            sort_written: false,
                            nulls_first: None,
                        }
                    };
                    let created_idx = t.create_index(&IndexSpec {
                        table: p_oid,
                        name: Some(format!("i{pname}_{col}")),
                        unique: false,
                        nulls_not_distinct: false,
                        method: IndexMethod::Btree,
                        user_am: 0,
                        keys: vec![key],
                        include: Vec::new(),
                        predicate: None,
                        options: Vec::new(),
                        if_not_exists: false,
                        concurrently: false,
                        only: false,
                        tablespace: None,
                    })?;
                    if let Some(io) = created_idx {
                        t.update_stats(io, |s| {
                            s.pages = 2;
                            s.tuples = *rows;
                        })?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(env)
    };
    let abc = vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4), ColumnSpec::new("c", TypeId::VARCHAR)];
    let abci = vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4), ColumnSpec::new("c", TypeId::INT4)];
    let env = make_part(
        &mut kv,
        &env,
        "prt1",
        PartitionKeySpec { strategy: b'r', items: vec![PartitionKeyItemSpec::column("a".into())] },
        abc.clone(),
        &[("prt1_p1", "0", "250", 125.0), ("prt1_p2", "250", "500", 125.0), ("prt1_p3", "500", "600", 50.0)],
        Some("a"),
        None,
    )?;
    let env = make_part(
        &mut kv,
        &env,
        "prt2",
        PartitionKeySpec { strategy: b'r', items: vec![PartitionKeyItemSpec::column("b".into())] },
        abc,
        &[("prt2_p1", "0", "250", 84.0), ("prt2_p2", "250", "500", 83.0), ("prt2_p3", "500", "600", 33.0)],
        Some("b"),
        None,
    )?;
    let env = make_part(
        &mut kv,
        &env,
        "prt1_e",
        PartitionKeySpec {
            strategy: b'r',
            items: vec![PartitionKeyItemSpec {
                column: None,
                expr: Some(StoredExpr::new("((a + b) / 2)")),
                expr_type: Some(TypeId::INT4),
                expr_collation: 0,
                collation: None,
                opclass: None,
                self_row: false,
            }],
        },
        abci,
        &[("prt1_e_p1", "0", "250", 125.0), ("prt1_e_p2", "250", "500", 125.0), ("prt1_e_p3", "500", "600", 50.0)],
        Some("ab2"),
        Some("((a + b) / 2)"),
    )?;
    let explain = |sql: &str| -> Result<Vec<String>> {
        let raw = pgarbor_sql::parse_one(sql)?;
        let bind_ctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bind_ctx)?;
        let ctx = crate::context::PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: crate::context::PlanOptions {
                enable_partitionwise_join: true,
                enable_partitionwise_aggregate: true,
                enable_hashjoin: false,
                for_explain: true,
                ..crate::context::PlanOptions::default()
            },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::planner::plan_statement(&bound.statement, &ctx)?;
        let sess = crate::explain_fmt::ExplainSession { planner: ctx.options.clone(), ..Default::default() };
        crate::explain::explain_plan(
            &plan,
            &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
            &sess,
        )
    };
    let lines = explain(
        "SELECT a, b FROM prt1 FULL JOIN prt2 p2(b,a,c) USING(a,b) WHERE a BETWEEN 490 AND 510 GROUP BY 1, 2 ORDER BY 1, 2",
    )?;
    // Without ANALYZE stats, estimated Merge Full Join output is 1 row/partition (so whole Sort beats
    // Merge Append). Verify that FULL JOIN never runs FULL partitionwise aggregation (which omits the
    // outer Group node) — i.e. if Merge Append is chosen, an outer Group MUST wrap it, and otherwise
    // a single outer Group wraps Sort -> Append.
    assert_eq!(lines.first().map(String::as_str), Some("Group"), "FULL JOIN must keep outer Group, got:\n{}", lines.join("\n"));
    assert!(
        lines.get(1).is_some_and(|l| l.contains("Group Key: (COALESCE(prt1.a, p2.a)), (COALESCE(prt1.b, p2.b))")),
        "lines:\n{}",
        lines.join("\n")
    );
    Ok(())
}

#[test]
fn parent_outer_rows_guard_push_pop_and_unwind() {
    assert_eq!(parent_outer_rows(0, 7), None);
    {
        let mut outer = HashMap::new();
        outer.insert((0, 7), 12.0);
        let _g1 = ParentRowsGuard::push(outer);
        assert_eq!(parent_outer_rows(0, 7), Some(12.0));
        assert_eq!(parent_outer_rows(1, 7), None);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut inner = HashMap::new();
            inner.insert((0, 7), 3.0);
            inner.insert((0, 8), 5.0);
            let _g2 = ParentRowsGuard::push(inner);
            assert_eq!(parent_outer_rows(0, 7), Some(3.0));
            assert_eq!(parent_outer_rows(0, 8), Some(5.0));
            panic!("unwind guard");
        }));
        assert!(panicked.is_err());
        assert_eq!(parent_outer_rows(0, 7), Some(12.0));
        assert_eq!(parent_outer_rows(0, 8), None);
    }
    assert_eq!(parent_outer_rows(0, 7), None);
}

#[test]
fn parent_member_rows_sums_leaf_partitions() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{
        ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec, PartitionOfSpec,
    };
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::partition::{BoundPositions, PartitionBound};
    use pgarbor_catalog::testing;

    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "pmr_parent".into(),
            owner: 10,
            kind: RelKind::PartitionedTable,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_key: Some(PartitionKeySpec { strategy: b'l', items: vec![PartitionKeyItemSpec::column("a".into())] }),
                ..CreateTableExtra::default()
            },
        })
        .map(|_| ())
    })?;
    let parent_oid = env.snapshot().user_relations().find(|r| r.name == "pmr_parent").expect("pmr_parent").oid;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let p1 = t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "pmr_p1".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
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
        })?;
        let p2 = t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "pmr_p2".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_of: Some(PartitionOfSpec {
                    parent: parent_oid,
                    bound: PartitionBound::Default,
                    positions: BoundPositions::default(),
                }),
                ..CreateTableExtra::default()
            },
        })?;
        let p1_oid = p1.expect("pmr_p1").table;
        let p2_oid = p2.expect("pmr_p2").table;
        t.update_stats(p1_oid, |s| {
            s.pages = 1;
            s.tuples = 30.0;
        })?;
        t.update_stats(p2_oid, |s| {
            s.pages = 1;
            s.tuples = 45.0;
        })?;
        Ok(())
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
    let base_scan = LogicalScan {
        rt_index: 1,
        source: ScanSource::Table {
            table: TableRef {
                oid: parent_oid,
                schema: "public".into(),
                name: "pmr_parent".into(),
                alias: "pmr_parent".into(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            },
            is_virtual: false,
        },
        quals: Vec::new(),
        policies: Vec::new(),
        with_rowid: false,
        system: Vec::new(),
        reads: None,
    };
    let ScanSource::Table { table, .. } = &base_scan.source else { unreachable!() };
    let members = inherit::members(&mut st, &base_scan, table)?;
    assert_eq!(members.len(), 2);
    let total = parent_member_rows(&st, &base_scan, table, &members, &[])?;
    assert_eq!(total, 75.0);
    Ok(())
}

#[test]
fn implied_single_table_quals_derives_inner_eq_and_skips_left_join() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{
        ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec,
    };
    use pgarbor_catalog::model::{Persistence, RelKind};

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        t.create_table(&CreateTableSpec {
            namespace: 2200,
            name: "istq_parent".into(),
            owner: 10,
            kind: RelKind::PartitionedTable,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_key: Some(PartitionKeySpec { strategy: b'l', items: vec![PartitionKeyItemSpec::column("a".into())] }),
                ..CreateTableExtra::default()
            },
        })
        .map(|_| ())
    })?;
    let parent_rel = env.snapshot().user_relations().find(|r| r.name == "istq_parent").expect("istq_parent");
    let parent_oid = parent_rel.oid;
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
    let bounds = st.partition_bounds(parent_rel)?;
    let mk_table = |oid: Oid, name: &str| TableRef {
        oid,
        schema: "public".into(),
        name: name.into(),
        alias: name.into(),
        ncols: 2,
        col_types: vec![TypeId::INT4, TypeId::INT4],
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
    };
    let t1_ref = mk_table(parent_oid, "t1");
    let t2_ref = mk_table(parent_oid, "t2");
    let scan1 = LogicalScan {
        rt_index: 1,
        source: ScanSource::Table { table: t1_ref.clone(), is_virtual: false },
        quals: Vec::new(),
        policies: Vec::new(),
        with_rowid: false,
        system: Vec::new(),
        reads: None,
    };
    let scan2 = LogicalScan {
        rt_index: 2,
        source: ScanSource::Table { table: t2_ref.clone(), is_virtual: false },
        quals: Vec::new(),
        policies: Vec::new(),
        with_rowid: false,
        system: Vec::new(),
        reads: None,
    };
    let int4eq = env
        .family_operators(1976)
        .into_iter()
        .find(|e| e.purpose == b's' && e.strategy == 3 && e.lefttype == TypeId::INT4.oid && e.righttype == TypeId::INT4.oid)
        .expect("int4 = operator")
        .operator;
    let t1_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let t2_a = BoundExpr::column(0, 2, 1, TypeId::INT4);
    let t2_b = BoundExpr::column(0, 2, 2, TypeId::INT4);
    let eq1 = crate::optimizer::equivclass::operation(&env, int4eq, 0, t1_a.clone(), t2_a.clone()).expect("t1.a = t2.a");
    let eq2 = crate::optimizer::equivclass::operation(&env, int4eq, 0, t1_a, t2_b.clone()).expect("t1.a = t2.b");
    let lp_for = |join_type: JoinType, nullable_t2: bool| {
        let lp = LogicalPlan {
            node: LogicalNode::Join(Box::new(crate::logical::LogicalJoin {
                join_type,
                left: LogicalPlan {
                    node: LogicalNode::Scan(Box::new(scan1.clone())),
                    vars: Vec::new(),
                    out: Vec::new(),
                    rels: vec![1],
                    level: 0,
                },
                right: LogicalPlan {
                    node: LogicalNode::Scan(Box::new(scan2.clone())),
                    vars: Vec::new(),
                    out: Vec::new(),
                    rels: vec![2],
                    level: 0,
                },
                quals: vec![eq1.clone(), eq2.clone()],
                lateral: false,
                above: None,
                from_list: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![1, 2],
            level: 0,
        };
        let found = vec![
            Table { scan: &scan1, table: &t1_ref, keys: Vec::new(), bounds: Rc::clone(&bounds), collations: Vec::new(), nullable: false },
            Table { scan: &scan2, table: &t2_ref, keys: Vec::new(), bounds: Rc::clone(&bounds), collations: Vec::new(), nullable: nullable_t2 },
        ];
        implied_single_table_quals(&st, &lp, &found)
    };
    let inner = lp_for(JoinType::Inner, false);
    assert!(inner[0].is_empty(), "t1 should have no implied single-table quals: {:?}", inner[0]);
    assert_eq!(inner[1].len(), 1, "expected t2.a = t2.b derived for INNER JOIN, got {:?}", inner[1]);
    assert!(same_eq_operands(&t2_a, &t2_b, &inner[1][0]), "unexpected implied qual: {:?}", inner[1][0]);

    let left = lp_for(JoinType::Left, true);
    assert!(left[0].is_empty() && left[1].is_empty(), "LEFT JOIN must not derive implied quals: {:?}", left);
    Ok(())
}
