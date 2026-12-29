use super::*;
use crate::context::PlanContext;
use crate::context::PlanOptions;
use crate::plan::TableRef;
use pgarbor_catalog::testing;
use pgarbor_sql::ir::{ArrayExpr, BoolExpr, NullTest, OpRef, ScalarArrayOp};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::TypeId;

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn col(attnum: i16) -> BoundExpr {
    BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, rt_index: 1, attnum, pos: 0 }), TypeId::INT4)
}

fn int(v: i32) -> BoundExpr {
    BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
}

fn opx(name: &str, l: BoundExpr, r: BoundExpr) -> BoundExpr {
    let op = OpRef { op: 0, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), TypeId::BOOL)
}

fn and(args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args })), TypeId::BOOL)
}

fn or(args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Or, args })), TypeId::BOOL)
}

fn scan_of(oid: u32, is_virtual: bool, quals: Vec<BoundExpr>) -> LogicalScan {
    let table = TableRef {
        check_as: None,
        select_cols: Vec::new(),
        select_acl: None,
        oid,
        schema: "public".to_string(),
        name: "t".to_string(),
        alias: "t".to_string(),
        ncols: 1,
        col_types: vec![TypeId::INT4],
    };
    LogicalScan { rt_index: 1, source: ScanSource::Table { table, is_virtual }, quals, with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None }
}

#[test]
fn selectivity_documented_values() -> Result<()> {
    assert!(close(selectivity(&opx("=", col(1), int(5)))?, 0.005));
    assert!(close(selectivity(&opx(">", col(1), int(1)))?, 1.0 / 3.0));
    assert!(close(selectivity(&opx("<>", col(1), int(1)))?, 0.995));
    assert!(close(selectivity(&opx("~~", col(1), int(1)))?, 0.005));
    assert!(close(selectivity(&opx("~~*", col(1), int(1)))?, 0.005));
    assert!(close(selectivity(&opx("~", col(1), int(1)))?, 0.005));
    assert!(close(selectivity(&opx("~*", col(1), int(1)))?, 0.005));
    assert!(close(selectivity(&opx("!~~", col(1), int(1)))?, 0.995));
    assert!(close(selectivity(&opx("!~~*", col(1), int(1)))?, 0.995));
    assert!(close(selectivity(&opx("!~", col(1), int(1)))?, 0.995));
    assert!(close(selectivity(&opx("!~*", col(1), int(1)))?, 0.995));
    assert!(close(selectivity(&opx("+", col(1), int(1)))?, 0.005));
    assert!(close(selectivity(&and(vec![opx(">", col(1), int(1)), opx("<", col(1), int(9))]))?, 0.005));
    // Reversed operands: 1 < a is a lower bound on a, so it pairs with a < 9.
    assert!(close(selectivity(&and(vec![opx("<", int(1), col(1)), opx("<", col(1), int(9))]))?, 0.005));
    // Different columns do not pair.
    assert!(close(selectivity(&and(vec![opx(">", col(1), int(1)), opx("<", col(2), int(9))]))?, 1.0 / 9.0));
    assert!(close(selectivity(&BoundExpr::bool_const(true))?, 1.0));
    assert!(close(selectivity(&BoundExpr::bool_const(false))?, 0.0));
    assert!(close(selectivity(&BoundExpr::null(TypeId::BOOL))?, 0.0));
    Ok(())
}

#[test]
fn selectivity_boolean_connectives_and_null_tests() -> Result<()> {
    let eq = || opx("=", col(1), int(5));
    assert!(close(selectivity(&and(vec![eq(), opx(">", col(2), int(1))]))?, 0.005 / 3.0));
    assert!(close(selectivity(&or(vec![eq(), eq()]))?, 0.005 + 0.005 - 0.005 * 0.005));
    let not = BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Not, args: vec![eq()] })), TypeId::BOOL);
    assert!(close(selectivity(&not)?, 0.995));
    let is_null = BoundExpr::new(
        ExprKind::NullTest(Box::new(NullTest { arg: col(1), is_null: true, row_semantics: false })),
        TypeId::BOOL,
    );
    assert!(close(selectivity(&is_null)?, 0.005));
    let is_not_null = BoundExpr::new(
        ExprKind::NullTest(Box::new(NullTest { arg: col(1), is_null: false, row_semantics: false })),
        TypeId::BOOL,
    );
    assert!(close(selectivity(&is_not_null)?, 0.995));
    Ok(())
}

#[test]
fn selectivity_scalar_array_op() -> Result<()> {
    let elems = vec![int(1), int(2), int(3)];
    let arr = BoundExpr::new(
        ExprKind::Array(Box::new(ArrayExpr { elements: elems, elem_type: 23, multidims: false })),
        TypeId::INT4_ARRAY,
    );
    let op = OpRef { op: 0, proc: 0, name: "=".to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
    let any = BoundExpr::new(
        ExprKind::ScalarArrayOp(Box::new(ScalarArrayOp { op, use_or: true, left: col(1), right: arr })),
        TypeId::BOOL,
    );
    assert!(close(selectivity(&any)?, 0.015));
    Ok(())
}

#[test]
fn table_rows_virtual_and_default() -> Result<()> {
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
    let user = scan_of(16384, false, Vec::new());
    let virt = scan_of(100, true, Vec::new());
    {
        let st = PlannerState::new(&ctx);
        assert!(close(table_rows(&st, &user)?, 1000.0));
        assert!(close(table_rows(&st, &virt)?, 100.0));
    }
    Ok(())
}

#[test]
fn scan_rows_apply_quals_with_minimum_one() -> Result<()> {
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
    let range = scan_of(16384, false, vec![opx(">", col(1), int(1)), opx("<", col(1), int(9))]);
    assert!(close(estimate_scan_rows(&st, &range)?, 5.0));
    let eq = scan_of(16384, false, vec![opx("=", col(1), int(5))]);
    assert!(close(estimate_scan_rows(&st, &eq)?, 5.0));
    let virt_eq = scan_of(100, true, vec![opx("=", col(1), int(5))]);
    assert!(close(estimate_scan_rows(&st, &virt_eq)?, 1.0));
    Ok(())
}

#[test]
fn join_rows_documented_values() -> Result<()> {
    assert!(close(join_rows(1000.0, 1000.0, JoinType::Inner, 1, 0)?, 5000.0));
    assert!(close(join_rows(1.0, 1.0, JoinType::Inner, 1, 0)?, 1.0));
    // Outer join keeps the preserved side.
    assert!(close(join_rows(10.0, 10.0, JoinType::Left, 1, 0)?, 10.0));
    assert!(close(join_rows(10.0, 1000.0, JoinType::Right, 1, 0)?, 1000.0));
    assert!(close(join_rows(10.0, 1000.0, JoinType::Full, 1, 0)?, 1000.0));
    // Semi join never exceeds the outer side.
    assert!(join_rows(1000.0, 1000.0, JoinType::Semi, 1, 0)? <= 1000.0);
    Ok(())
}

#[test]
fn groups_default_distinct() -> Result<()> {
    assert!(close(estimate_groups(1000.0, 0)?, 1.0));
    assert!(close(estimate_groups(1000.0, 1)?, 200.0));
    assert!(close(estimate_groups(1000.0, 2)?, 1000.0));
    assert!(close(estimate_groups(0.0, 1)?, 1.0));
    Ok(())
}

#[test]
fn sort_cost_grows_n_log_n() -> Result<()> {
    let s1000 = cost_node("sort", 1000.0, 8, &[])?;
    let s100 = cost_node("sort", 100.0, 8, &[])?;
    assert!(s1000.startup_cost > s100.startup_cost);
    assert!(close(s1000.startup_cost, 2.0 * 0.0025 * 1000.0 * 1000f64.log2()));
    assert!(s1000.total_cost > s100.total_cost);
    assert_eq!(s1000.width, 8);
    Ok(())
}

#[test]
fn seqscan_and_unknown_shape() -> Result<()> {
    let e = cost_node("seqscan", 1000.0, 100, &[])?;
    assert!(close(e.total_cost, 1000.0 * 100.0 / 8192.0 + 1000.0 * 0.01));
    assert!(close(e.rows, 1000.0));
    assert!(cost_node("no-such-shape", 1.0, 0, &[]).is_err());
    Ok(())
}

#[test]
fn values_scan_costs_operator_and_tuple_per_row() -> Result<()> {
    // PG: EXPLAIN of a 3-row VALUES list is 0.00..0.04, of a 2-row one 0.00..0.03 (cost_valuesscan).
    let three = cost_node("values", 3.0, 4, &[])?;
    let two = cost_node("values", 2.0, 16, &[])?;
    assert!(close(three.total_cost, 0.0375));
    assert!(close(two.total_cost, 0.025));
    Ok(())
}

#[test]
fn selectivity_subplans_use_pg_default_half() -> Result<()> {
    use pgarbor_sql::ir::{SubLinkKind, SubPlanRef};
    for kind in [SubLinkKind::Exists, SubLinkKind::Any, SubLinkKind::All, SubLinkKind::Row, SubLinkKind::Scalar] {
        let sub = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: Vec::new(),
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        assert!(close(selectivity(&sub)?, 0.5), "kind={kind:?}");
        let negated = BoundExpr::not(sub);
        assert!(close(selectivity(&negated)?, 0.5), "NOT kind={kind:?}");
    }
    Ok(())
}

#[test]
fn logical_rows_respects_distinct_pk_and_postponed_srf() -> Result<()> {
    use crate::logical::{LogicalDistinct, LogicalProject};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_sql::ir::FuncCallExpr;

    let (mut kv, env) = testing::bootstrapped()?;
    let mut oid = 0;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "b_cost".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("c_id", TypeId::INT4)],
        constraints: vec![ConstraintSpec {
            name: Some("b_cost_pkey".to_string()),
            kind: ConstraintSpecKind::PrimaryKey {
                columns: vec!["id".to_string()],
                include: Vec::new(),
            },
            deferrable: false,
            initially_deferred: false,
            period: false,
            not_valid: false,
            enforced: true,
            index_options: Vec::new(),
            index_tablespace: None,
            child_checks: Vec::new(),
            position: None,
            check_system_vars: false,
        }],
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| {
        if let Some(created) = t.create_table(&spec)? {
            oid = created.table;
        }
        Ok(())
    })?;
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
    let id = col(1);
    let scan = LogicalPlan {
        node: LogicalNode::Scan(Box::new(scan_of(oid, false, Vec::new()))),
        vars: vec![id.clone()],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let distinct = LogicalPlan {
        node: LogicalNode::Distinct(Box::new(LogicalDistinct { input: scan, key_slots: vec![0], on: true })),
        vars: vec![id.clone()],
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    // PK column preserves base row estimate (2260) instead of collapsing to DEFAULT_NUM_DISTINCT (200).
    let distinct_rows = logical_rows(&st, &distinct)?;
    assert!(distinct_rows > 200.0, "expected PK distinct rows > 200, got {distinct_rows}");
    let gs = BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: 1067,
            name: "generate_series".to_string(),
            args: vec![int(1), int(2)],
            variadic: false,
            retset: true,
            volatility: Volatility::Immutable,
            strict: true,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            input_collation: 0,
            packed_arg: false,
            identity_next: false,
            written_args: None,
        })),
        TypeId::INT4,
    );
    let proj = LogicalPlan {
        node: LogicalNode::Project(Box::new(LogicalProject {
            input: distinct,
            exprs: vec![id, gs],
            n_visible: 2,
            has_srf: true,
        })),
        vars: Vec::new(),
        out: Vec::new(),
        rels: vec![1],
        level: 0,
    };
    let proj_rows = logical_rows(&st, &proj)?;
    assert!(close(proj_rows, distinct_rows * 2.0), "expected {distinct_rows} * 2, got {proj_rows}");
    Ok(())
}
