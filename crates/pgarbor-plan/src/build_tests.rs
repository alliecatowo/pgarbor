use super::*;
use crate::context::{PlanContext, PlanOptions};
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{AccessNeeded, BoundValues, JoinItem, OutputColumn, RangeColumn, RangeFunction, TargetEntry};
use pgarbor_types::Datum;

fn int4_column(name: &str) -> RangeColumn {
    RangeColumn {
        name: name.to_string(),
        ty: TypeId::INT4,
        dropped: false,
        mark: Default::default(),
    }
}

/// `alias` = a function scan `f() AS alias(col int4)`.
fn function_entry(alias: &str, col: &str) -> RangeEntry {
    RangeEntry {
        kind: RangeKind::Function {
            funcs: vec![RangeFunction {
                expr: BoundExpr::null(TypeId::INT4),
                columns: vec![int4_column(col)],
            }],
            with_ordinality: false,
        },
        alias: alias.to_string(),
        columns: vec![int4_column(col)],
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    }
}

#[test]
fn one_row_scan_has_no_columns() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let scan = LogicalScan {
        rt_index: 0,
        source: ScanSource::OneRow,
        quals: Vec::new(),
        with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
    };
    let plan = scan_to_plan(&mut st, &[], scan)?;
    assert!(plan.vars.is_empty());
    assert!(plan.out.is_empty());
    assert!(plan.rels.is_empty());
    assert!(matches!(plan.node, LogicalNode::Scan(_)));
    Ok(())
}

#[test]
fn function_scan_exposes_entry_columns() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let entries = vec![function_entry("g", "n")];
    let scan = build_range_scan(&mut st, &entries, 1, &ScanExtras::default())?;
    match &scan.source {
        ScanSource::Function { funcs, with_ordinality } => {
            assert_eq!(funcs.len(), 1);
            assert!(funcs[0].columns == vec![TypeId::INT4]);
            assert!(!*with_ordinality);
        }
        other => panic!("unexpected scan source: {other:?}"),
    }
    let plan = scan_to_plan(&mut st, &entries, scan)?;
    assert!(plan.vars == vec![BoundExpr::column(0, 1, 1, TypeId::INT4)]);
    assert_eq!(plan.rels, vec![1]);
    assert_eq!(plan.out.len(), 1);
    assert_eq!(plan.out[0].name, "n");
    Ok(())
}

#[test]
fn explicit_inner_join_without_quals_keeps_both_sides() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let entries = vec![function_entry("a", "x"), function_entry("b", "y")];
    let item = FromItem::Join(Box::new(JoinItem {
        kind: JoinKind::Inner,
        left: FromItem::Range(1),
        right: FromItem::Range(2),
        quals: None,
        using: Vec::new(),
        using_alias: None,
        alias: None,
    }));
    let plan = build_from_item(&mut st, &entries, &item, &ScanExtras::default())?;
    assert_eq!(plan.rels, vec![1, 2]);
    assert_eq!(plan.vars.len(), 2);
    assert_eq!(plan.level, st.current_level());
    match &plan.node {
        LogicalNode::Join(join) => {
            assert_eq!(join.join_type, JoinType::Inner);
            assert!(join.quals.is_empty());
            assert!(!join.lateral);
        }
        other => panic!("unexpected node: {other:?}"),
    }
    Ok(())
}

#[test]
fn virtual_relation_is_not_a_dependency() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let entries = vec![RangeEntry {
        kind: RangeKind::Relation {
            oid: 1259,
            schema: "pg_catalog".to_string(),
            name: "pg_class".to_string(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        },
        alias: "c".to_string(),
        columns: Vec::new(),
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    }];
    let scan = build_range_scan(&mut st, &entries, 1, &ScanExtras::default())?;
    match &scan.source {
        ScanSource::Table { table, is_virtual } => {
            assert!(*is_virtual);
            assert_eq!(table.oid, 1259);
            assert_eq!(table.alias, "c");
        }
        other => panic!("unexpected scan source: {other:?}"),
    }
    assert!(st.dep_relations.is_empty());
    Ok(())
}

#[test]
fn unknown_relation_is_an_error() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let entries = vec![RangeEntry {
        kind: RangeKind::Relation {
            oid: 99_999,
            schema: "public".to_string(),
            name: "missing".to_string(),
            rel_kind: RelKind::Table,
            only: false,
            pseudo: None,
            sample: None,
        },
        alias: "missing".to_string(),
        columns: Vec::new(),
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    }];
    assert!(build_range_scan(&mut st, &entries, 1, &ScanExtras::default()).is_err());
    Ok(())
}

/// `(VALUES (0), (100)) v(pct)`: PostgreSQL pulls the subquery up, so EXPLAIN names the
/// scan `"*VALUES*"` with the default column names, not the alias `v(pct)`.
#[test]
fn values_entry_is_named_by_its_pulled_up_values_range() {
    let values = RangeEntry {
        kind: RangeKind::Values {
            values: BoundValues {
                rows: vec![vec![BoundExpr::null(TypeId::INT4)]],
                types: vec![TypeId::INT4],
            },
        },
        alias: "v".to_string(),
        columns: vec![int4_column("pct")],
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    let names = range_names(&[values]);
    assert_eq!(names, vec![("*VALUES*".to_string(), vec!["column1".to_string()])]);
}

#[test]
fn select_without_from_is_project_over_one_row() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let sel = BoundSelect {
        target_list: vec![TargetEntry {
            expr: BoundExpr::bool_const(true),
            name: "bool".to_string(),
            junk: false,
            origin: None,
        }],
        ..BoundSelect::empty()
    };
    let q = BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output: vec![OutputColumn {
            name: "bool".to_string(),
            ty: TypeId::BOOL,
            origin: None,
        }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let plan = build_query(&mut st, &q)?;
    assert_eq!(plan.vars.len(), 1);
    match &plan.node {
        LogicalNode::Project(project) => match &project.input.node {
            LogicalNode::Scan(scan) => assert!(matches!(scan.source, ScanSource::OneRow)),
            other => panic!("unexpected input: {other:?}"),
        },
        other => panic!("unexpected node: {other:?}"),
    }
    Ok(())
}

#[test]
fn shift_levels_up_adjusts_only_outer_refs() -> Result<()> {
    let expr = BoundExpr::column(0, 1, 2, TypeId::INT8);
    assert_eq!(shift_levels_up(expr.clone(), 0)?, expr);
    assert_eq!(shift_levels_up(expr.clone(), 2)?, BoundExpr::column(2, 1, 2, TypeId::INT8));
    Ok(())
}

#[test]
fn collapse_whole_row_field_reads_live_composite_attribute() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    // Resolve pg_type (relation OID 1247) rowtype so we test a real composite type.
    let rowtype = env.snapshot().relation(1247).expect("pg_type exists").rowtype;
    let whole = BoundExpr::column(0, 1, 0, TypeId::of(rowtype));
    let sel = BoundExpr::new(
        ExprKind::FieldSelect(Box::new(pgarbor_sql::ir::FieldSelect {
            arg: whole,
            field: 1,
            field_name: "oid".to_string(),
        })),
        TypeId::OID,
    );
    let collapsed = collapse_whole_row_field(&env, sel);
    assert_eq!(collapsed, BoundExpr::column(0, 1, 1, TypeId::OID));
    Ok(())
}

#[test]
fn push_order_by_into_union_all_appends_resjunk_sort_key() -> Result<()> {
    let (mut kv, mut env) = testing::bootstrapped()?;
    for ddl in ["create table u1 (id int)", "create table u2 (id int)"] {
        let raw = pgarbor_sql::parse_one(ddl)?;
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx)?;
        let (_, next) = testing::run(&mut kv, &env, |t| match &bound.statement {
            pgarbor_sql::ir::BoundStatement::CreateTable(s) => t.create_table(s).map(|_| ()),
            _ => Ok(()),
        })?;
        env = next;
    }
    let sql = "select 1 - id as c from (select id from u1 t1 union all select id * 2 from u2 t2) ss order by c";
    let raw = pgarbor_sql::parse_one(sql)?;
    let bctx = pgarbor_sql::BindContext {
        env: &env,
        session: pgarbor_sql::BindSession { database: "postgres".into() },
        io_config: pgarbor_types::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = pgarbor_sql::bind(&raw, &bctx)?;
    let pgarbor_sql::ir::BoundStatement::Query(q) = bound.statement else {
        panic!("expected query");
    };
    let QueryBody::Select(sel) = &q.body else {
        panic!("expected select");
    };
    let (pushed_sel, pushed_q) = push_order_by_into_union_all(sel, &q).expect("should push order by");
    assert_eq!(pushed_sel.target_list.len(), 2);
    assert!(pushed_sel.target_list[1].junk);
    assert_eq!(pushed_q.order_by[0].target_idx, 1);
    let RangeKind::Subquery { query: sub_q } = &pushed_sel.range_table[0].kind else {
        panic!("expected subquery");
    };
    assert_eq!(sub_q.output.len(), 2);
    Ok(())
}

#[test]
fn without_unread_outputs_replaces_consts_and_defers_lateral_outer_refs() {
    let make_sel = |exprs: Vec<BoundExpr>| BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(BoundSelect {
            range_table: Vec::new(),
            from: Vec::new(),
            where_: None,
            group_by: pgarbor_sql::ir::GroupBy::default(),
            having: None,
            windows: Vec::new(),
            distinct: DistinctSpec::None,
            target_list: exprs
                .into_iter()
                .enumerate()
                .map(|(i, expr)| pgarbor_sql::ir::TargetEntry {
                    expr,
                    name: format!("c{}", i + 1),
                    junk: false,
                    origin: None,
                })
                .collect(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: false,
        })),
        output: Vec::new(),
        order_by: Vec::new(),
        limit: Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8)),
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };

    // Constant non-NULL output is replaced with NULL (join:4843).
    let q_const = make_sel(vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)]);
    let rewritten = without_unread_outputs(&q_const, &[], true).expect("const replaced");
    let QueryBody::Select(sel) = &rewritten.body else { unreachable!() };
    assert_eq!(sel.target_list[0].expr, BoundExpr::null(TypeId::INT4));

    // Already-NULL output is a no-op.
    let q_null = make_sel(vec![BoundExpr::null(TypeId::INT4)]);
    assert!(without_unread_outputs(&q_null, &[], true).is_none());

    // Outer-column output in a simple table-less lateral subquery is deferred (join:4800).
    let q_outer = make_sel(vec![
        BoundExpr::column(1, 1, 1, TypeId::INT4),
        BoundExpr::constant(Datum::Int4(7), TypeId::INT4),
    ]);
    let deferred = without_unread_outputs(&q_outer, &[], true).expect("const replaced, outer deferred");
    let QueryBody::Select(sel) = &deferred.body else { unreachable!() };
    assert_eq!(sel.target_list[0].expr, BoundExpr::column(1, 1, 1, TypeId::INT4));
    assert_eq!(sel.target_list[1].expr, BoundExpr::null(TypeId::INT4));

    // When defer_lateral is false, the outer column is replaced immediately.
    let eager = without_unread_outputs(&q_outer, &[], false).expect("both replaced");
    let QueryBody::Select(sel) = &eager.body else { unreachable!() };
    assert_eq!(sel.target_list[0].expr, BoundExpr::null(TypeId::INT4));
    assert_eq!(sel.target_list[1].expr, BoundExpr::null(TypeId::INT4));
}
