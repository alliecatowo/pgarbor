//! Unit tests for `binder::types` (split from `types.rs`).
use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_common::SqlState;
use pgarbor_types::oids;
use pgarbor_types::IoConfig;
use sqlparser::ast::{Expr, SelectItem, SetExpr, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

/// The data type written in `SELECT CAST(x AS <sql_type>)` (sqlparser only; no SQL-01 needed).
fn cast_type(sql_type: &str) -> DataType {
    let text = format!("SELECT CAST(x AS {sql_type})");
    let mut stmts = Parser::parse_sql(&PostgreSqlDialect {}, &text).expect("test SQL parses");
    let stmt = stmts.pop().expect("one statement");
    let Statement::Query(query) = stmt else { panic!("query expected") };
    let SetExpr::Select(select) = query.body.as_ref() else { panic!("select expected") };
    match select.projection.first() {
        Some(SelectItem::UnnamedExpr(Expr::Cast { data_type, .. })) => data_type.clone(),
        other => panic!("cast expected, got {other:?}"),
    }
}

/// Run `f` with a binder over the bootstrapped catalog (connected database `postgres`).
fn with_binder<T>(f: impl FnOnce(&mut Binder) -> Result<T>) -> Result<T> {
    let (_kv, env) = testing::bootstrapped()?;
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new("x");
    let mut b = Binder::new(&ctx, &src);
    f(&mut b)
}

fn name_of(sql_type: &str) -> Result<TypeName> {
    let dt = cast_type(sql_type);
    with_binder(|b| data_type_to_type_name(b, &dt, Some(1)))
}

fn resolve(sql_type: &str) -> Result<ResolvedType> {
    let dt = cast_type(sql_type);
    with_binder(|b| resolve_data_type(b, &dt, Some(1)))
}

fn expect_err<T>(r: Result<T>) -> PgError {
    match r {
        Ok(_) => panic!("error expected"),
        Err(e) => e,
    }
}

#[test]
fn integer_family_names() {
    assert_eq!(name_of("int").unwrap().name, "integer");
    assert_eq!(name_of("integer").unwrap().name, "integer");
    assert_eq!(name_of("int4").unwrap().name, "int4");
    assert_eq!(name_of("int2").unwrap().name, "smallint");
    assert_eq!(name_of("smallint").unwrap().name, "smallint");
    assert_eq!(name_of("int8").unwrap().name, "bigint");
    assert_eq!(name_of("bigint").unwrap().name, "bigint");
    assert_eq!(resolve("int").unwrap().id.oid, oids::INT4);
    assert_eq!(resolve("int8").unwrap().id.oid, oids::INT8);
}

#[test]
fn integer_with_parenthesis_is_syntax_error() {
    let e = expect_err(name_of("int(11)"));
    assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
}

#[test]
fn float_family() {
    assert_eq!(resolve("real").unwrap().id.oid, oids::FLOAT4);
    assert_eq!(resolve("float4").unwrap().id.oid, oids::FLOAT4);
    assert_eq!(resolve("double precision").unwrap().id.oid, oids::FLOAT8);
    assert_eq!(resolve("float8").unwrap().id.oid, oids::FLOAT8);
    assert_eq!(resolve("float").unwrap().id.oid, oids::FLOAT8);
    assert_eq!(resolve("float(24)").unwrap().id.oid, oids::FLOAT4);
    assert_eq!(resolve("float(25)").unwrap().id.oid, oids::FLOAT8);
    assert_eq!(resolve("float(53)").unwrap().id.oid, oids::FLOAT8);
    let e = expect_err(resolve("float(54)"));
    assert!(e.sqlstate == SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "precision for type float must be less than 54 bits");
    let e = expect_err(resolve("float(0)"));
    assert_eq!(e.message, "precision for type float must be at least 1 bit");
}

#[test]
fn numeric_with_typmod() {
    let id = resolve("numeric(10,2)").unwrap().id;
    assert_eq!(id.oid, oids::NUMERIC);
    // ((precision << 16) | scale) + VARHDRSZ
    assert_eq!(id.typmod, (10 << 16 | 2) + 4);
    assert_eq!(name_of("decimal(7)").unwrap().typmods, vec![7]);
    assert_eq!(name_of("dec").unwrap().name, "numeric");
    assert_eq!(resolve("numeric").unwrap().id.typmod, -1);
}

#[test]
fn text_search_types() {
    // sqlparser parses these as dedicated DataType variants, not as custom names.
    assert_eq!(resolve("tsvector").unwrap().id.oid, oids::TSVECTOR);
    assert_eq!(resolve("tsquery").unwrap().id.oid, oids::TSQUERY);
    assert_eq!(resolve("tsquery[]").unwrap().id.oid, oids::TSQUERY_ARRAY);
}

#[test]
fn character_types() {
    let id = resolve("varchar(5)").unwrap().id;
    assert_eq!(id.oid, oids::VARCHAR);
    assert_eq!(id.typmod, 5 + 4);
    assert_eq!(resolve("varchar").unwrap().id.typmod, -1);
    assert_eq!(resolve("character varying(10)").unwrap().id.typmod, 14);
    // `char` without a length is `character(1)`: typmod 5.
    let id = resolve("char").unwrap().id;
    assert_eq!(id.oid, oids::BPCHAR);
    assert_eq!(id.typmod, 5);
    assert_eq!(resolve("character(3)").unwrap().id.typmod, 7);
    assert_eq!(resolve("text").unwrap().id.oid, oids::TEXT);
    // `"char"` (quoted) is the one-byte internal type.
    assert_eq!(resolve("\"char\"").unwrap().id.oid, 18);
    let e = expect_err(name_of("varchar(max)"));
    assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
}

#[test]
fn boolean_bytea_uuid_json() {
    assert_eq!(resolve("bool").unwrap().id.oid, oids::BOOL);
    assert_eq!(resolve("boolean").unwrap().id.oid, oids::BOOL);
    assert_eq!(resolve("bytea").unwrap().id.oid, oids::BYTEA);
    assert_eq!(resolve("uuid").unwrap().id.oid, oids::UUID);
    assert_eq!(resolve("json").unwrap().id.oid, oids::JSON);
    assert_eq!(resolve("jsonb").unwrap().id.oid, oids::JSONB);
    assert_eq!(resolve("date").unwrap().id.oid, oids::DATE);
}

#[test]
fn time_and_timestamp_zones() {
    let id = resolve("timestamp(3) with time zone").unwrap().id;
    assert_eq!(id.oid, oids::TIMESTAMPTZ);
    assert_eq!(id.typmod, 3);
    assert_eq!(resolve("timestamp").unwrap().id.oid, oids::TIMESTAMP);
    assert_eq!(resolve("timestamptz").unwrap().id.oid, oids::TIMESTAMPTZ);
    assert_eq!(resolve("time with time zone").unwrap().id.oid, oids::TIMETZ);
    let id = resolve("time(2) without time zone").unwrap().id;
    assert_eq!(id.oid, oids::TIME);
    assert_eq!(id.typmod, 2);
}

#[test]
fn interval_fields() {
    let tn = name_of("interval year to month").unwrap();
    assert_eq!(tn.name, "interval");
    assert_eq!(tn.interval_range, Some(ivf::YEAR | ivf::MONTH));
    let tn = name_of("interval day to second(3)").unwrap();
    assert_eq!(tn.interval_range, Some(ivf::DAY | ivf::HOUR | ivf::MINUTE | ivf::SECOND));
    assert_eq!(tn.typmods, vec![3]);
    assert_eq!(name_of("interval").unwrap().interval_range, None);
    let id = resolve("interval year to month").unwrap().id;
    assert_eq!(id.oid, oids::INTERVAL);
    assert_eq!(id.typmod, ((ivf::YEAR | ivf::MONTH) << 16) | 0xFFFF);
}

#[test]
fn arrays_count_dimensions() {
    let r = resolve("int[]").unwrap();
    assert_eq!((r.id.oid, r.ndims), (oids::INT4_ARRAY, 1));
    let r = resolve("integer ARRAY").unwrap();
    assert_eq!((r.id.oid, r.ndims), (oids::INT4_ARRAY, 1));
    let r = resolve("int[3][4]").unwrap();
    assert_eq!((r.id.oid, r.ndims), (oids::INT4_ARRAY, 2));
    let r = resolve("int[][]").unwrap();
    assert_eq!((r.id.oid, r.ndims), (oids::INT4_ARRAY, 2));
    let r = resolve("int4").unwrap();
    assert_eq!(r.ndims, 0);
    // The element typmod is kept on the array type.
    let r = resolve("varchar(5)[]").unwrap();
    assert_eq!(r.ndims, 1);
    assert_eq!(r.id.typmod, 9);
    assert_ne!(r.id.oid, oids::VARCHAR);
}

#[test]
fn custom_names() {
    let tn = name_of("public.mood").unwrap();
    assert_eq!(tn.schema.as_deref(), Some("public"));
    assert_eq!(tn.name, "mood");
    assert!(!tn.quoted);
    let tn = name_of("\"MyType\"").unwrap();
    assert_eq!(tn.name, "MyType");
    assert!(tn.quoted);
    let tn = name_of("MyType").unwrap();
    assert_eq!(tn.name, "mytype");
    let tn = name_of("postgres.public.t").unwrap();
    assert_eq!(tn.schema.as_deref(), Some("public"));
    assert_eq!(tn.name, "t");
    let e = expect_err(name_of("otherdb.public.t"));
    assert!(e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(e.message, "cross-database references are not implemented: otherdb.public.t");
}

#[test]
fn unknown_types_are_undefined_objects() {
    let e = expect_err(resolve("nope"));
    assert!(e.sqlstate == SqlState::UNDEFINED_OBJECT);
    assert_eq!(e.message, "type \"nope\" does not exist");
    assert_eq!(e.position, Some(1));
    let e = expect_err(resolve("tinyint"));
    assert!(e.sqlstate == SqlState::UNDEFINED_OBJECT);
    assert_eq!(e.message, "type \"tinyint\" does not exist");
    let e = expect_err(resolve("binary(10)"));
    assert!(e.sqlstate == SqlState::UNDEFINED_OBJECT);
    assert_eq!(e.message, "type \"binary\" does not exist");
}

#[test]
fn non_integer_modifier_is_syntax_error() {
    let e = expect_err(name_of("mood(abc)"));
    assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
}

#[test]
fn resolve_type_by_name_builtin_and_missing() {
    let name = ObjectName::from(vec![sqlparser::ast::Ident::new("int4")]);
    let oid = with_binder(|b| resolve_type_by_name(b, &name)).unwrap().oid;
    assert_eq!(oid, oids::INT4);
    let missing = ObjectName::from(vec![sqlparser::ast::Ident::new("nosuchtype")]);
    let e = expect_err(with_binder(|b| resolve_type_by_name(b, &missing)));
    assert!(e.sqlstate == SqlState::UNDEFINED_OBJECT);
    assert_eq!(e.message, "type \"nosuchtype\" does not exist");
}

#[test]
fn user_type_by_name() {
    let name = ObjectName::from(vec![sqlparser::ast::Ident::new("mood")]);
    let r = with_binder(|b| resolve_type_by_name(b, &name));
    assert!(r.is_err());
}
