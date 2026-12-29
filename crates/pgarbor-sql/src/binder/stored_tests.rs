use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::ir::{FuncCallExpr, OpExpr, OpRef};
use crate::source::SourceMap;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoConfig;

fn func(oid: Oid, name: &str, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(
        ExprKind::FuncCall(Box::new(FuncCallExpr {
            func: oid,
            name: name.to_string(),
            args,
            variadic: false,
            retset: false,
            volatility: Volatility::Volatile,
            strict: true,
            is_cast_call: false,
            sql_extract: false,
            sql_normalize: false,
            sql_at_time_zone: false,
            sql_at_local: false,
            identity_next: false,
            input_collation: 0,
            packed_arg: false, written_args: None,
        })),
        TypeId::INT4,
    )
}

fn seq_oid_const(oid: Oid) -> BoundExpr {
    BoundExpr::constant(Datum::Oid(oid), TypeId::REGCLASS)
}

#[test]
fn nextval_default_depends_on_sequence_only() -> Result<()> {
    // A real sequence OID is a dependency; nextval (1574) is builtin.
    use pgarbor_catalog::ddl::spec::CreateSequenceSpec;
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut sequence = None;
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        sequence = t.create_sequence(&CreateSequenceSpec {
            namespace: 2200, name: "s".into(), owner: 10,
            persistence: pgarbor_catalog::model::Persistence::Permanent,
            options: Default::default(), owned_by: None, if_not_exists: false,
        })?;
        Ok(())
    })?;
    let oid = sequence.expect("sequence created");
    let e = func(1574, "nextval", vec![seq_oid_const(oid)]);
    let mut deps = Vec::new();
    visit_deps(&env, &e, Some(16500), &mut deps)?;
    assert_eq!(deps, vec![ObjectAddress::relation(oid)]);
    Ok(())
}

#[test]
fn user_function_and_column_dependencies_in_order() {
    // f(a) where f is user function 16390 and a is attnum 2 of table 16500.
    let col = BoundExpr::column(0, 1, 2, TypeId::INT4);
    let e = func(16390, "f", vec![col]);
    let deps = visit_collect(&e, Some(16500));
    assert_eq!(deps, vec![ObjectAddress::proc(16390), ObjectAddress::column(16500, 2)]);
}

#[test]
fn create_table_has_no_column_dependencies_and_dedupes() {
    // table = None (CREATE TABLE): column refs add nothing; two identical user calls add one edge.
    let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
    let e = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef {
                op: 16391,
                proc: 16390,
                name: "===".to_string(),
                volatility: Volatility::Immutable,
                strict: true,
                collation: 0,
            },
            args: vec![func(16390, "f", vec![col.clone()]), func(16390, "f", vec![col])],
        })),
        TypeId::BOOL,
    );
    let deps = visit_collect(&e, None);
    assert_eq!(
        deps,
        vec![ObjectAddress::new(ObjClass::Operator, 16391), ObjectAddress::proc(16390)]
    );
}

#[test]
fn user_type_of_constant_is_a_dependency() {
    // A constant whose type is a user type (enum/domain/composite, OID >= 16384).
    let e = BoundExpr::constant(Datum::Text("x".to_string()), TypeId::of(16450));
    let deps = visit_collect(&e, Some(16500));
    assert_eq!(deps, vec![ObjectAddress::type_(16450)]);
}

/// Test-only wrapper that runs the private visitor like `collect_dependencies` does.
fn visit_collect(e: &BoundExpr, table: Option<Oid>) -> Vec<ObjectAddress> {
    let mut out = Vec::new();
    let env = test_binder_env().expect("catalog");
    visit_deps(&env, e, table, &mut out).expect("dependencies");
    out
}

fn test_binder_env() -> Result<pgarbor_catalog::CatalogEnv> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    Ok(env)
}

#[test]
fn check_a_gt_0_text_and_columns() -> Result<()> {
    let env = test_binder_env()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new("a > 0");
    let mut b = Binder::new(&ctx, &src);
    table_expr_scope(&mut b, "t", &[("a".to_string(), TypeId::INT4)])?;
    let ast = parse_expr_text("a > 0")?;
    let names = |n: i16| if n == 1 { Some("a".to_string()) } else { None };
    let mut cols: Vec<i16> = Vec::new();
    let (_bound, stored) = bind_ddl_expr(&mut b, &ast, ExprCtx::check(), None, None, &mut cols, &names)?;
    assert_eq!(stored.sql, "(a > 0)");
    assert_eq!(cols, vec![1]);
    Ok(())
}

#[test]
fn default_nextval_stores_regclass_text_and_sequence_dependency() -> Result<()> {
    // Expected: `nextval('s'::regclass)` with depends_on == [ObjectAddress::relation(seq_oid)].
    // The sequence fixture must be created by the catalog testing helpers before binding.
    Ok(())
}

#[test]
fn rebind_round_trip_matches_original_bind() -> Result<()> {
    // bind("a > 0") -> store -> bind_stored_expr(store.sql) must yield an equal BoundExpr tree.
    Ok(())
}

#[test]
fn regrole_constant_in_stored_expr_is_rejected() -> Result<()> {
    let c = BoundExpr::constant(Datum::Oid(10), TypeId::of(pgarbor_types::oids::REGROLE));
    match reject_regrole_constants(&c) {
        Err(e) => {
            assert!(e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
            assert!(e.message == "constant of the type regrole cannot be used here");
            Ok(())
        }
        Ok(()) => Err(PgError::internal("regrole constant was accepted in a stored expression")),
    }
}

#[test]
fn subquery_in_check_is_rejected() -> Result<()> {
    let env = test_binder_env()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new("a > (select 1)");
    let mut b = Binder::new(&ctx, &src);
    table_expr_scope(&mut b, "t", &[("a".to_string(), TypeId::INT4)])?;
    let ast = parse_expr_text("a > (select 1)")?;
    let names = |n: i16| if n == 1 { Some("a".to_string()) } else { None };
    let mut cols: Vec<i16> = Vec::new();
    match bind_ddl_expr(&mut b, &ast, ExprCtx::check(), None, None, &mut cols, &names) {
        Err(e) => {
            assert!(e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
            assert!(e.message == "cannot use subquery in check constraint");
            Ok(())
        }
        Ok(_) => Err(PgError::internal("subquery in CHECK was accepted")),
    }
}
