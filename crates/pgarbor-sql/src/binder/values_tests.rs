use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use sqlparser::ast::{Ident, SetExpr, Statement};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

/// Parse `sql` (a bare VALUES statement) and return its `Values` body.
fn values_of(sql: &str) -> Values {
    let stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL parses");
    match stmts.into_iter().next() {
        Some(Statement::Query(q)) => match *q.body {
            SetExpr::Values(v) => v,
            other => panic!("expected VALUES, got {other:?}"),
        },
        other => panic!("expected a query, got {other:?}"),
    }
}

/// Bind the VALUES in `sql` against a bootstrapped catalog. Returns an owned result.
fn bind(sql: &str, targets: Option<&[InsertTargetCol]>) -> Result<BoundValues> {
    let (_kv, env) = testing::bootstrapped()?;
    let values = values_of(sql);
    let src = SourceMap::new(sql);
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut b = Binder::new(&ctx, &src);
    bind_values_body(&mut b, &values, targets)
}

fn int_text_targets() -> [InsertTargetCol; 2] {
    [
        InsertTargetCol { attnum: 1, name: "a".to_string(), ty: TypeId::INT4, indirect: None, pos: Some(9) },
        InsertTargetCol { attnum: 2, name: "b".to_string(), ty: TypeId::TEXT, indirect: None, pos: Some(12) },
    ]
}

#[test]
fn standalone_default_is_rejected() {
    let err = bind("values (default)", None).err().expect("DEFAULT must be rejected");
    assert_eq!(err.message, "DEFAULT is not allowed in this context");
    assert_eq!(err.position, Some(9));
}

#[test]
fn insert_more_expressions_than_targets() {
    let targets = int_text_targets();
    let err = bind("values (default, default, default)", Some(&targets[..])).err().expect("too many cells");
    assert_eq!(err.message, "INSERT has more expressions than target columns");
    assert_eq!(err.position, Some(27));
}

#[test]
fn insert_more_targets_than_expressions() {
    let targets = int_text_targets();
    let err = bind("values (default)", Some(&targets[..])).err().expect("too few cells");
    assert_eq!(err.message, "INSERT has more target columns than expressions");
    assert_eq!(err.position, Some(12));
}

#[test]
fn output_columns_use_column_n_names_or_aliases() {
    let values = BoundValues { rows: Vec::new(), types: vec![TypeId::INT4, TypeId::TEXT] };
    let cols = values_output_columns(&values, &[]);
    assert_eq!(cols[0].name, "column1");
    assert_eq!(cols[1].name, "column2");
    let aliased = values_output_columns(&values, &["x".to_string()]);
    assert_eq!(aliased[0].name, "x");
    assert_eq!(aliased[1].name, "column2");
}

#[test]
fn default_keyword_detection() {
    assert!(is_default_keyword(&Expr::Identifier(Ident::new("DEFAULT"))));
    assert!(is_default_keyword(&Expr::Identifier(Ident::new("default"))));
    assert!(!is_default_keyword(&Expr::Identifier(Ident::with_quote('"', "DEFAULT"))));
    assert!(!is_default_keyword(&Expr::Identifier(Ident::new("defaults"))));
}

#[test]
fn standalone_common_types() {
    let v = bind("values (1,'a'),(2,'b')", None).ok().expect("binds");
    assert_eq!(v.types, vec![TypeId::INT4, TypeId::TEXT]);
}

#[test]
fn standalone_numeric_column() {
    let v = bind("values (1),(2.5)", None).ok().expect("binds");
    assert_eq!(v.types, vec![TypeId::NUMERIC]);
}

#[test]
fn standalone_length_mismatch() {
    let err = bind("values (1),(1,2)", None).err().expect("mismatch");
    assert_eq!(err.message, "VALUES lists must all be the same length");
}

#[test]
fn insert_default_maps_to_set_to_default() {
    let targets = int_text_targets();
    let v = bind("values (1, default)", Some(&targets[..])).ok().expect("binds");
    assert_eq!(v.types, vec![TypeId::INT4, TypeId::TEXT]);
    let second = &v.rows[0][1];
    assert!(matches!(second.kind, ExprKind::SetToDefault { attnum: 2 }));
    assert_eq!(second.ty, TypeId::TEXT);
}

#[test]
fn fast_insert_row_matches_slow_path_and_fallbacks() {
    let (_kv, env) = testing::bootstrapped().expect("bootstrap");
    let targets = [
        InsertTargetCol { attnum: 1, name: "c2".to_string(), ty: TypeId::INT2, indirect: None, pos: Some(1) },
        InsertTargetCol { attnum: 2, name: "c4".to_string(), ty: TypeId::INT4, indirect: None, pos: Some(2) },
        InsertTargetCol { attnum: 3, name: "c8".to_string(), ty: TypeId::INT8, indirect: None, pos: Some(3) },
        InsertTargetCol { attnum: 4, name: "ct".to_string(), ty: TypeId::TEXT, indirect: None, pos: Some(4) },
        InsertTargetCol { attnum: 5, name: "cb".to_string(), ty: TypeId::BOOL, indirect: None, pos: Some(5) },
    ];
    let kinds: Vec<FastColKind> = targets.iter().map(classify_fast_col).collect();
    assert_eq!(
        kinds,
        vec![FastColKind::Int2, FastColKind::Int4, FastColKind::Int8, FastColKind::Text, FastColKind::Bool]
    );

    let sql = "values \
        (-32768, -2147483648, -9223372036854775808, '', false), \
        (32767, 2147483647, 9223372036854775807, 'hello', true), \
        (0, 0, 0, 'it''s', true), \
        (null, null, null, null, null), \
        (default, default, default, default, default)";
    let values = values_of(sql);
    let src = SourceMap::new(sql);
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut b = Binder::new(&ctx, &src);
    let ectx = ExprCtx::values();

    for (row_idx, row) in values.rows.iter().enumerate() {
        let fast = try_bind_fast_insert_row(&row.content, &targets, &kinds)
            .unwrap_or_else(|| panic!("row {row_idx} should take fast path"));
        let slow = bind_insert_row_slow(&mut b, &row.content, &targets, ectx).expect("slow path binds");
        assert_eq!(fast.len(), slow.len());
        for (col_idx, (f, s)) in fast.iter().zip(slow.iter()).enumerate() {
            assert_eq!(f.ty, s.ty, "row {row_idx} col {col_idx} ty mismatch");
            assert_eq!(f.collation, s.collation, "row {row_idx} col {col_idx} collation mismatch");
            // For int2 and int4-ranged int8, slow wraps Const(Int4) in an implicit Cast; fast
            // emits the already-typed Const directly (same ty, collation, and integer value).
            match (col_idx, &f.kind, &s.kind) {
                (0, ExprKind::Const(Datum::Int2(fv)), ExprKind::Cast(c)) => {
                    assert!(matches!(c.arg.kind, ExprKind::Const(Datum::Int4(sv)) if sv == i32::from(*fv)));
                }
                (2, ExprKind::Const(Datum::Int8(fv)), ExprKind::Cast(c)) => {
                    assert!(matches!(c.arg.kind, ExprKind::Const(Datum::Int4(sv)) if i64::from(sv) == *fv));
                }
                _ => assert_eq!(f, s, "row {row_idx} col {col_idx} BoundExpr mismatch"),
            }
        }
    }

    // Fallback cases must return None so the slow path preserves exact PG diagnostics/positions.
    let one_col = |ty: TypeId, indirect: Option<Indirect>| [InsertTargetCol {
        attnum: 1,
        name: "x".to_string(),
        ty,
        indirect,
        pos: Some(1),
    }];
    for (sql, ty) in [
        ("values (2147483648)", TypeId::INT4),
        ("values (-2147483649)", TypeId::INT4),
        ("values (32768)", TypeId::INT2),
        ("values (-32769)", TypeId::INT2),
        ("values (9223372036854775808)", TypeId::INT8),
        ("values (-9223372036854775809)", TypeId::INT8),
        ("values ('1')", TypeId::INT4),
        ("values (1 + 2)", TypeId::INT4),
        ("values (1, 2)", TypeId::INT4),
        ("values (1.5)", TypeId::INT4),
        ("values (-true)", TypeId::BOOL),
        ("values ('abc')", TypeId::new(oids::VARCHAR, 9)),
        ("values ('abc')", TypeId::new(oids::TEXT, 9)),
    ] {
        let v = values_of(sql);
        let t = one_col(ty, None);
        let k = [classify_fast_col(&t[0])];
        if ty.typmod != -1 {
            assert_eq!(k[0], FastColKind::Slow, "expected Slow for {sql} / {ty:?}");
        }
        assert!(
            try_bind_fast_insert_row(&v.rows[0].content, &t, &k).is_none(),
            "expected fallback for {sql} / {ty:?}"
        );
    }

    // Embedded NUL byte in text must fall back to slow path for 22021.
    let nul_row = [Expr::Value(sqlparser::ast::ValueWithSpan {
        value: Value::SingleQuotedString("a\0b".to_string()),
        span: sqlparser::tokenizer::Span::empty(),
    })];
    let text_col = one_col(TypeId::TEXT, None);
    assert!(try_bind_fast_insert_row(&nul_row, &text_col, &[FastColKind::Text]).is_none());

    // Wrong row length (too few columns) must fall back.
    let short = values_of("values (1, 2)");
    assert!(try_bind_fast_insert_row(&short.rows[0].content, &targets, &kinds).is_none());

    // Indirect target column must classify as Slow.
    let ind = one_col(TypeId::INT4, Some(Indirect { kind: IndirectKind::Element, pos: Some(1) }));
    assert_eq!(classify_fast_col(&ind[0]), FastColKind::Slow);

    // Passing FastColKind::Slow directly must return None.
    let ok_row = values_of("values (1)");
    assert!(try_bind_fast_insert_row(&ok_row.rows[0].content, &ind, &[FastColKind::Slow]).is_none());
}

#[test]
fn fast_int4_text_row_matches_generic_fast_and_falls_back() {
    let targets = int_text_targets();
    let kinds = [FastColKind::Int4, FastColKind::Text];
    for sql in [
        "values (0, '')",
        "values (42, 'v42')",
        "values (2147483647, 'max')",
        "values (null, 'x')",
        "values (7, null)",
        "values (null, null)",
    ] {
        let v = values_of(sql);
        let fast = try_bind_fast_int4_text_row(&v.rows[0].content).expect("fast int4/text");
        let generic = try_bind_fast_insert_row(&v.rows[0].content, &targets, &kinds).expect("generic fast");
        assert_eq!(fast, generic, "mismatch for {sql}");
    }
    for sql in [
        "values (-1, 'neg')",
        "values (2147483648, 'ovf')",
        "values (1, default)",
        "values (1)",
        "values (1, 'a', 'b')",
    ] {
        let v = values_of(sql);
        assert!(try_bind_fast_int4_text_row(&v.rows[0].content).is_none(), "expected fallback for {sql}");
    }
}
