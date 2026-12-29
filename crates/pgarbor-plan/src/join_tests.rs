use super::*;
use crate::context::{PlanContext, PlanOptions};
use crate::logical::{LogicalScan, ScanSource};
use crate::plan::TableRef;
use pgarbor_catalog::testing;
const INT4: pgarbor_common::Oid = 23;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;

const INT4_EQ: Oid = 96;
const INT4_LT: Oid = 97;

fn col(rt: u32, attnum: i16) -> BoundExpr {
    BoundExpr::column(0, rt, attnum, TypeId::INT4)
}

fn binop(name: &str, oid: Oid, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = OpRef { op: oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), ty: TypeId::BOOL, collation: 0 }
}

fn one_row_plan(rt: u32) -> LogicalPlan {
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: rt,
            source: ScanSource::OneRow,
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![rt],
        level: 0,
    }
}

fn table_plan(rt: u32, oid: Oid, ncols: u32) -> LogicalPlan {
    let table = TableRef {
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
        oid,
        schema: "public".to_string(),
        name: format!("t{rt}"),
        alias: format!("t{rt}"),
        ncols,
        col_types: vec![TypeId::INT4; ncols as usize],
    };
    LogicalPlan {
        node: LogicalNode::Scan(Box::new(LogicalScan {
            rt_index: rt,
            source: ScanSource::Table { table, is_virtual: false },
            quals: Vec::new(),
            with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
        })),
        vars: (1..=ncols as i16).map(|a| col(rt, a)).collect(),
        out: (1..=ncols).map(|a| crate::plan::OutCol { name: format!("c{a}"), ty: TypeId::INT4 }).collect(),
        rels: vec![rt],
        level: 0,
    }
}

#[test]
fn equi_key_is_extracted_in_either_order() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let left = vec![1u32];
    let right = vec![2u32];
    let quals = vec![
        binop("=", INT4_EQ, col(1, 1), col(2, 1)),
        binop("=", INT4_EQ, col(2, 2), col(1, 2)),
        binop("<", INT4_LT, col(1, 1), col(2, 3)),
    ];
    let (keys, residual) = extract_equi_keys(&st, &quals, &left, &right)?;
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0].left, col(1, 1));
    assert_eq!(keys[0].right, col(2, 1));
    // Swapped operands: the left-input expression is put first.
    assert_eq!(keys[1].left, col(1, 2));
    assert_eq!(keys[1].right, col(2, 2));
    assert_eq!(residual.len(), 1);
    Ok(())
}

#[test]
fn constant_side_is_not_an_equi_key() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let quals = vec![binop("=", INT4_EQ, col(1, 1), BoundExpr::param(1, TypeId::INT4))];
    let (keys, residual) = extract_equi_keys(&st, &quals, &[1], &[2])?;
    assert!(keys.is_empty());
    assert_eq!(residual.len(), 1);
    Ok(())
}

#[test]
fn full_join_without_keys_is_0a000() -> Result<()> {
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
    let j = LogicalJoin {
        join_type: JoinType::Full,
        left: one_row_plan(1),
        right: one_row_plan(2),
        quals: vec![binop("<", INT4_LT, col(1, 1), col(2, 1))],
        lateral: false,
        above: None,
        from_list: None,
    };
    let err = match plan_join(&mut st, &j, 0.0) {
        Ok(_) => return Err(PgError::internal("FULL JOIN without keys must fail")),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(
        err.message,
        "FULL JOIN is only supported with merge-joinable or hash-joinable join conditions"
    );
    Ok(())
}

#[test]
fn keyless_full_join_on_false_keeps_syntactic_order() -> Result<()> {
    let (env, oids) = testing::with_tables(&[
        ("small_r", &[("a", INT4)]),
        ("big_l", &[("a", INT4)]),
    ])?;
    use pgarbor_catalog::model::stats::RowsWritten;
    let big = oids[1];
    let written = move |t: Oid| {
        let rows = if t == big { 10_000 } else { 2 };
        Ok(Some(RowsWritten { rows, versions: rows }))
    };
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions::default(),
        rows_written: Some(Box::new(written)),
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let j = LogicalJoin {
        join_type: JoinType::Full,
        left: table_plan(1, oids[1], 1),
        right: table_plan(2, oids[0], 1),
        quals: vec![BoundExpr::bool_const(false)],
        lateral: false,
        above: None,
        from_list: None,
    };
    let node = plan_join(&mut st, &j, 0.0)?;
    match &node.kind {
        NodeKind::HashJoin(h) => {
            assert_eq!(h.join_type, JoinType::Full);
            assert!(h.outer_keys.is_empty());
            assert!(h.inner_keys.is_empty());
            assert_eq!(h.outer.vars, vec![col(1, 1)]);
            assert_eq!(h.inner.vars, vec![col(2, 1)]);
        }
        other => return Err(PgError::internal(format!("expected keyless HashJoin, got {other:?}"))),
    }
    Ok(())
}

#[test]
fn full_join_with_non_commutable_user_operator_swaps_to_valid_side() -> Result<()> {
    use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_types::names::TypeName;

    let (mut kv, env) = testing::bootstrapped()?;
    let mk_table = |name: &str, col_name: &str| CreateTableSpec {
        namespace: 2200,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new(col_name, TypeId::of(INT4))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&mk_table("t1", "b")).map(|_| ()))?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&mk_table("t2", "a")).map(|_| ()))?;
    let int4_tn = TypeName {
        schema: None,
        name: "int4".to_string(),
        quoted: false,
        typmods: Vec::new(),
        deferred_typmod: None,
        array_dims: 0,
        interval_range: None,
    };
    let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
    let op_name = QName { schema: Some("public".to_string()), name: "=".to_string() };
    let defs = vec![
        def("procedure", Some(DefVal::Oper(QName { schema: Some("pg_catalog".to_string()), name: "int4eq".to_string() }))),
        def("leftarg", Some(DefVal::Type { tn: int4_tn.clone(), setof: false, qname: None })),
        def("rightarg", Some(DefVal::Type { tn: int4_tn, setof: false, qname: None })),
        def("merges", None),
    ];
    let mut op_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        op_oid = t.create_operator(&op_name, &defs)?;
        Ok(())
    })?;
    let t1_oid = env.snapshot().user_relations().find(|r| r.name == "t1").map(|r| r.oid)
        .ok_or_else(|| PgError::internal("missing t1"))?;
    let t2_oid = env.snapshot().user_relations().find(|r| r.name == "t2").map(|r| r.oid)
        .ok_or_else(|| PgError::internal("missing t2"))?;

    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        options: PlanOptions { enable_hashjoin: false, enable_mergejoin: true, ..PlanOptions::default() },
        rows_written: None,
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    // `t2.a = t1.b` has `t2` on the left of a non-commutable user merge operator.
    // Distinct type OIDs keep it out of `extract_equi_keys` so `two_types_in` handles it.
    let mut left = table_plan(1, t1_oid, 1);
    let mut t1_col = col(1, 1);
    t1_col.ty = TypeId::of(pgarbor_common::FIRST_NORMAL_OID + 40);
    left.vars = vec![t1_col.clone()];
    let j = LogicalJoin {
        join_type: JoinType::Full,
        left,
        right: table_plan(2, t2_oid, 1),
        quals: vec![binop("=", op_oid, col(2, 1), t1_col)],
        lateral: false,
        above: None,
        from_list: None,
    };
    let node = plan_join(&mut st, &j, 0.0)?;
    // Must NOT return 0A000; must swap so t2 (rt 2) is outer and Project restores t1 ++ t2 order.
    match &node.kind {
        NodeKind::Project(p) => match &p.input.kind {
            NodeKind::HashJoin(h) => {
                assert_eq!(h.join_type, JoinType::Full);
                assert_eq!(h.outer.vars, vec![col(2, 1)]);
            }
            other => return Err(PgError::internal(format!("expected HashJoin under Project, got {other:?}"))),
        },
        other => return Err(PgError::internal(format!("expected Project restoring left++right order, got {other:?}"))),
    }
    Ok(())
}

#[test]
fn lateral_rewrite_deduplicates_outer_columns() {
    let left_rels = [1u32];
    let mut params: Vec<(ColumnRef, TypeId)> = Vec::new();
    let a = lateral_rewrite(col(1, 1), 0, &left_rels, &mut params);
    let b = lateral_rewrite(col(1, 1), 0, &left_rels, &mut params);
    let c = lateral_rewrite(col(2, 1), 0, &left_rels, &mut params);
    assert_eq!(params.len(), 1);
    assert_eq!(a.kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
    assert_eq!(b.kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
    // Columns of the right side are left alone.
    assert_eq!(c, col(2, 1));
}

#[test]
fn rewrite_nestloop_params_keeps_compound_outer_expr_intact() -> Result<()> {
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
    let st = PlannerState::new(&ctx);
    let compound = binop("+", 551, col(2, 1), col(2, 2));
    let mut node = PlanNode::new(
        NodeKind::SeqScan(crate::plan::SeqScan {
            table: TableRef {
                oid: 1,
                schema: "public".to_string(),
                name: "p1".to_string(),
                alias: "p1".to_string(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
            },
            filter: Some(binop("=", INT4_EQ, col(3, 1), compound.clone())),
            with_rowid: false,
            system: Vec::new(),
            needed: vec![true],
            sample: None,
            tid: None,
        }),
        vec![crate::plan::OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
    );
    let mut params = Vec::new();
    rewrite_nestloop_params(&st, &mut node, 0, 0, &[1, 2], std::slice::from_ref(&compound), &mut params)?;
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].0, compound);
    let NodeKind::SeqScan(scan) = node.kind else {
        return Err(PgError::internal("expected SeqScan"));
    };
    let Some(ExprKind::Op(eq)) = scan.filter.map(|e| e.kind) else {
        return Err(PgError::internal("expected Op filter"));
    };
    assert_eq!(eq.args[1].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
    Ok(())
}

#[test]
fn equi_join_builds_hash_on_smaller_side() -> Result<()> {
    let (env, oids) = testing::with_tables(&[("t1", &[("a", INT4), ("b", INT4)]), ("t2", &[("a", INT4), ("b", INT4)])])?;
    use pgarbor_catalog::model::stats::RowsWritten;
    let large = oids[0];
    let written = move |t: Oid| {
        let rows = if t == large { 1_000_000 } else { 10 };
        Ok(Some(RowsWritten { rows, versions: rows }))
    };
    let ctx = PlanContext {
        env: &env,
        param_types: Vec::new(),
        param_values: None,
        // PostgreSQL prefers a merge join for these sizes.
        options: PlanOptions { enable_mergejoin: false, ..PlanOptions::default() },
        rows_written: Some(Box::new(written)),
        notices: Default::default(),
        functions: Default::default(),
    };
    let mut st = PlannerState::new(&ctx);
    let j = LogicalJoin {
        join_type: JoinType::Inner,
        left: table_plan(1, oids[0], 2),
        right: table_plan(2, oids[1], 2),
        quals: vec![binop("=", INT4_EQ, col(1, 1), col(2, 1))],
        lateral: false,
        above: None,
        from_list: None,
    };
    let node = plan_join(&mut st, &j, 0.0)?;
    match &node.kind {
        NodeKind::HashJoin(h) => {
            // The smaller input (u, 10 rows) is the build side and therefore the inner child.
            assert_eq!(h.outer_keys, vec![col(1, 1)]);
            assert_eq!(h.inner_keys, vec![col(2, 1)]);
        }
        other => return Err(PgError::internal(format!("expected HashJoin, got {other:?}"))),
    }
    Ok(())
}

#[test]
fn non_equi_join_uses_materialized_nested_loop() -> Result<()> {
    let (env, oids) = testing::with_tables(&[
        ("t1", &[("a", INT4), ("b", INT4)]),
        ("t2", &[("a", INT4), ("b", INT4), ("c", INT4), ("d", INT4)]),
    ])?;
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
    let j = LogicalJoin {
        join_type: JoinType::Inner,
        left: table_plan(1, oids[0], 2),
        right: table_plan(2, oids[1], 4),
        quals: vec![binop("<", INT4_LT, col(1, 1), col(2, 4))],
        lateral: false,
        above: None,
        from_list: None,
    };
    let node = plan_join(&mut st, &j, 0.0)?;
    match &node.kind {
        NodeKind::NestedLoop(n) => {
            assert!(n.qual.is_some());
            assert!(matches!(n.inner.kind, NodeKind::Materialize(_)));
        }
        other => return Err(PgError::internal(format!("expected NestedLoop, got {other:?}"))),
    }
    Ok(())
}
