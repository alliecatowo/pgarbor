use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::parser::cursor::{parse_simple, SimpleStatement};
use crate::source::SourceMap;
use pgarbor_catalog::ddl::schema::NewDatabase;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use pgarbor_types::{Datum, TypeId};

fn make_insert_rows() -> Vec<Vec<BoundExpr>> {
    vec![
        vec![
            BoundExpr::new(ExprKind::Const(Datum::Int2(1)), TypeId::INT2),
            BoundExpr::new(ExprKind::Const(Datum::Int4(2)), TypeId::INT4),
            BoundExpr::new(ExprKind::Const(Datum::Int8(3)), TypeId::INT8),
            BoundExpr::new(ExprKind::Const(Datum::Bool(true)), TypeId::BOOL),
            BoundExpr::new(ExprKind::Const(Datum::Float4(1.5)), TypeId::FLOAT4),
            BoundExpr::new(ExprKind::Const(Datum::Float8(2.5)), TypeId::FLOAT8),
            BoundExpr::new(ExprKind::Const(Datum::Oid(42)), TypeId::OID),
            BoundExpr::new(ExprKind::Const(Datum::Null), TypeId::NUMERIC),
            BoundExpr::new(ExprKind::Const(Datum::Text("hello".into())), TypeId::TEXT),
            BoundExpr::new(ExprKind::Const(Datum::Null), TypeId::TEXT),
        ],
        vec![
            BoundExpr::new(ExprKind::SetToDefault { attnum: 1 }, TypeId::INT4),
            BoundExpr::new(ExprKind::SetToDefault { attnum: 2 }, TypeId::TEXT),
            // Pre-populated nonzero collation must fall back to `a.expr`.
            BoundExpr::new(ExprKind::Const(Datum::Int4(9)), TypeId::INT4).collated(oids::DEFAULT_COLLATION),
            BoundExpr::new(ExprKind::Const(Datum::Text("pre".into())), TypeId::TEXT).collated(9999),
            BoundExpr::new(ExprKind::SetToDefault { attnum: 3 }, TypeId::TEXT).collated(9999),
            // Non-fast-path OID (VARCHAR) and non-Const expression (COLLATE).
            BoundExpr::new(ExprKind::Const(Datum::Text("vc".into())), TypeId::VARCHAR),
            BoundExpr::new(
                ExprKind::Collate(Box::new(CollateExpr {
                    arg: BoundExpr::new(ExprKind::Const(Datum::Text("c".into())), TypeId::TEXT),
                    collation: oids::C_COLLATION,
                })),
                TypeId::TEXT,
            ),
        ],
    ]
}

fn bind_insert_template(env: &pgarbor_catalog::CatalogEnv, db_name: &str) -> BoundStatement {
    let ins = match parse_simple("INSERT INTO t VALUES (1)").unwrap().pop().unwrap() {
        SimpleStatement::Ordinary(r) => r,
        other => panic!("expected ordinary insert, got {other:?}"),
    };
    let ctx = BindContext {
        env,
        session: BindSession { database: db_name.to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    super::super::bind(&ins, &ctx).unwrap().statement
}

fn assert_insert_fast_path_matches_full(env: &pgarbor_catalog::CatalogEnv, db_name: &str, expect_icu: bool) {
    assert_eq!(env.is_icu_collation(oids::DEFAULT_COLLATION), expect_icu);
    let mut fast_stmt = bind_insert_template(env, db_name);
    let rows = make_insert_rows();
    let mut ref_rows = rows.clone();
    if let BoundStatement::Insert(ref mut ins) = fast_stmt {
        ins.source = InsertSource::Values(rows);
    } else {
        panic!("expected BoundStatement::Insert");
    }
    let src = SourceMap::new("");
    let ctx = BindContext {
        env,
        session: BindSession { database: db_name.to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let b = Binder::new(&ctx, &src);
    assign_statement(&b, &mut fast_stmt).unwrap();

    let mut slow = Assign { b: &b, levels: Vec::new(), withs: Vec::new(), case_operands: Vec::new() };
    slow.nested(|a| {
        if let BoundStatement::Insert(ref mut ins) = fast_stmt {
            a.set_ranges(&mut ins.range_table.clone())?;
        }
        for row in &mut ref_rows {
            for e in row {
                a.expr(e)?;
            }
        }
        Ok(())
    })
    .unwrap();

    let fast_rows = match fast_stmt {
        BoundStatement::Insert(ins) => match ins.source {
            InsertSource::Values(rows) => rows,
            _ => panic!("expected InsertSource::Values"),
        },
        _ => panic!("expected BoundStatement::Insert"),
    };
    assert_eq!(fast_rows, ref_rows);
    // Spot check TEXT collation matches expectation (0 for standard, DEFAULT_COLLATION for ICU).
    let expected_text = if expect_icu { oids::DEFAULT_COLLATION } else { 0 };
    assert_eq!(fast_rows[0][8].collation, expected_text);
    assert_eq!(fast_rows[1][1].collation, expected_text);
}

#[test]
fn insert_values_fast_path_matches_full_expr_standard_and_icu() {
    let (mut kv, env0) = testing::bootstrapped().unwrap();
    let ddl = match parse_simple("CREATE TABLE t (id int)").unwrap().pop().unwrap() {
        SimpleStatement::Ordinary(r) => r,
        other => panic!("expected ordinary ddl, got {other:?}"),
    };
    let ctx0 = BindContext {
        env: &env0,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let spec = match super::super::bind(&ddl, &ctx0).unwrap().statement {
        BoundStatement::CreateTable(spec) => *spec,
        other => panic!("expected CreateTable, got {other:?}"),
    };
    let (_, env_std) = testing::run(&mut kv, &env0, |t| t.create_table(&spec).map(|_| ())).unwrap();
    assert_insert_fast_path_matches_full(&env_std, "postgres", false);

    // Create an ICU-provider database and verify TEXT Const / SetToDefault receive DEFAULT_COLLATION.
    let mut icu_db_oid = 0;
    let (_, env_after_db) = testing::run(&mut kv, &env_std, |t| {
        let (oid, _) = t.create_database(
            &NewDatabase {
                name: "icu_test",
                owner: None,
                template: Some("template0"),
                encoding: Some(pgarbor_types::text::encoding::UTF8),
                lc_collate: None,
                lc_ctype: None,
                locale: Some("en-US"),
                is_builtin_locale: false,
                is_icu_locale: true,
                icu_rules: None,
                locale_provider: Some(b'i'),
                collation_version: None,
                connection_limit: -1,
                is_template: false,
                allow_connections: true,
                tablespace: None,
                strategy: None,
                oid: None,
            },
            None,
        )?;
        icu_db_oid = oid;
        Ok(())
    })
    .unwrap();
    let env_icu = env_after_db.with_session(10, icu_db_oid);
    assert_insert_fast_path_matches_full(&env_icu, "icu_test", true);
}
