use super::*;
use pgarbor_sql::ir::{OutputColumn, TargetEntry};
use pgarbor_types::TypeId;

#[test]
fn pull_up_subquery_sublinks_keeps_semi_join_inside_lateral_subquery() -> Result<()> {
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
    let int_col = |name: &str| RangeColumn { name: name.into(), ty: TypeId::INT4, dropped: false, mark: Default::default() };
    let t1_a_in_t3 = BoundExpr::column(2, 1, 1, TypeId::INT4);
    let t3_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let add_op = pgarbor_sql::ir::OpRef { op: 551, proc: 177, name: "+".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 };
    let eq_op = pgarbor_sql::ir::OpRef { op: 96, proc: 65, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 };
    let t3_target = BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: add_op, args: vec![t1_a_in_t3, t3_a] })), TypeId::INT4);
    let rel_kind = |alias: &str| RangeKind::Relation {
        oid: 99999,
        schema: "pg_temp".into(),
        name: alias.into(),
        rel_kind: pgarbor_catalog::model::RelKind::Table,
        only: false,
        pseudo: None,
        sample: None,
    };
    let t3_query = BoundQuery {
        body: QueryBody::Select(Box::new(BoundSelect {
            range_table: vec![RangeEntry {
                kind: rel_kind("tbl_rs"),
                alias: "t3".into(),
                written_alias: true,
                columns: vec![int_col("a")],
                lateral: false,
                visible: true,
                access: Default::default(),
            }],
            from: vec![FromItem::Range(1)],
            where_: None,
            target_list: vec![TargetEntry { expr: t3_target, name: "?column?".into(), junk: false, origin: None }],
            group_by: Default::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: false,
        })),
        ctes: Vec::new(),
        output: vec![OutputColumn { name: "?column?".into(), ty: TypeId::INT4, origin: None }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let t2_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let sublink = BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Any,
            test: Some(Box::new(t2_a)),
            ops: vec![eq_op],
            eq_ops: Vec::new(),
            subquery: Arc::new(t3_query),
        })),
        TypeId::BOOL,
    );
    let t2_query = BoundQuery {
        body: QueryBody::Select(Box::new(BoundSelect {
            range_table: vec![RangeEntry {
                kind: rel_kind("tbl_rs"),
                alias: "t2".into(),
                written_alias: true,
                columns: vec![int_col("a")],
                lateral: false,
                visible: true,
                access: Default::default(),
            }],
            from: vec![FromItem::Range(1)],
            where_: Some(sublink),
            target_list: vec![TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "a".into(), junk: false, origin: None }],
            group_by: Default::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: true,
        })),
        ctes: Vec::new(),
        output: vec![OutputColumn { name: "a".into(), ty: TypeId::INT4, origin: None }],
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    };
    let outer = BoundSelect {
        range_table: vec![
            RangeEntry {
                kind: rel_kind("tbl_rs"),
                alias: "t1".into(),
                written_alias: true,
                columns: vec![int_col("a")],
                lateral: false,
                visible: true,
                access: Default::default(),
            },
            RangeEntry {
                kind: RangeKind::Subquery { query: Box::new(t2_query) },
                alias: "unnamed_subquery".into(),
                written_alias: false,
                columns: vec![int_col("a")],
                lateral: true,
                visible: true,
                access: Default::default(),
            },
        ],
        from: vec![FromItem::Join(Box::new(JoinItem {
            kind: JoinKind::Inner,
            left: FromItem::Range(1),
            right: FromItem::Range(2),
            quals: Some(BoundExpr::bool_const(true)),
            using: Vec::new(),
            using_alias: None,
            alias: None,
        }))],
        where_: None,
        target_list: vec![TargetEntry { expr: BoundExpr::column(0, 1, 1, TypeId::INT4), name: "a".into(), junk: false, origin: None }],
        group_by: Default::default(),
        having: None,
        distinct: DistinctSpec::None,
        windows: Vec::new(),
        has_aggs: false,
        has_windows: false,
        has_target_srfs: false,
        has_sublinks: false,
    };
    let rewritten = pull_up_subquery_sublinks(&mut st, &outer)?.expect("subquery sublink pulled up");
    let RangeKind::Subquery { query } = &rewritten.range_table[1].kind else { unreachable!() };
    let QueryBody::Select(sub) = &query.body else { unreachable!() };
    assert!(sub.where_.is_none());
    let [FromItem::Join(j)] = sub.from.as_slice() else { panic!("expected Semi Join in subquery FROM: {:?}", sub.from) };
    assert_eq!(j.kind, JoinKind::Semi);
    Ok(())
}
