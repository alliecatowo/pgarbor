use super::*;
use pgarbor_sql::ir::{BoolExpr, BoolOp, BoundExpr, ColumnRef, ExprKind, NullTest, OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::oids;

fn sample_info() -> RemoteTableInfo {
    RemoteTableInfo {
        server_name: "srv".into(),
        remote_schema: "public".into(),
        remote_table: "remote_t".into(),
        columns: vec![
            (1, 0, "id".into(), TypeId::of(oids::INT4), false),
            (2, 1, "name".into(), TypeId::of(oids::TEXT), false),
            (3, 2, "gone".into(), TypeId::of(oids::INT4), true),
        ],
    }
}

#[test]
fn option_validation_matches_pg187_contexts() {
    assert!(valid_options(SERVER).contains(&"host"));
    assert!(valid_options(SERVER).contains(&"fetch_size"));
    assert!(!valid_options(SERVER).contains(&"table_name"));
    assert!(valid_options(USER_MAPPING).contains(&"user"));
    assert!(valid_options(USER_MAPPING).contains(&"password_required"));
    assert!(valid_options(USER_MAPPING).contains(&"sslcert"));
    assert!(valid_options(SERVER).contains(&"sslcert"));
    assert!(valid_options(TABLE).contains(&"schema_name"));
    assert!(valid_options(TABLE).contains(&"table_name"));
    assert!(valid_options(COLUMN).contains(&"column_name"));
}

#[test]
fn deparse_select_and_pushdown() {
    let info = sample_info();
    let col_id = BoundExpr::new(
        ExprKind::Column(ColumnRef { rt_index: 1, attnum: 1, levels_up: 0, pos: 0 }),
        TypeId::of(oids::INT4),
    );
    let eq = BoundExpr::new(
        ExprKind::Op(Box::new(OpExpr {
            op: OpRef { op: 96, proc: 65, name: "=".into(), volatility: Volatility::Immutable, strict: true, collation: 0 },
            args: vec![col_id.clone(), BoundExpr::constant(Datum::Int4(42), TypeId::of(oids::INT4))],
        })),
        TypeId::of(oids::BOOL),
    );
    let is_not_null = BoundExpr::new(
        ExprKind::NullTest(Box::new(NullTest { arg: col_id, is_null: false, row_semantics: false })),
        TypeId::of(oids::BOOL),
    );
    let both = BoundExpr::new(
        ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![eq, is_not_null] })),
        TypeId::of(oids::BOOL),
    );
    let (pushed, residual) = split_filter(&info, Some(&both)).expect("split");
    assert!(residual.is_none());
    let select = deparse_select_stmt_for_rel(&info, pushed.as_deref()).expect("select");
    assert_eq!(select, "SELECT id, name FROM public.remote_t WHERE (id = 42) AND (id IS NOT NULL)");
}

#[test]
fn shippable_op_rejects_custom_and_non_default_collation() {
    let info = sample_info();
    let col = BoundExpr::new(
        ExprKind::Column(ColumnRef { rt_index: 1, attnum: 1, levels_up: 0, pos: 0 }),
        TypeId::of(oids::INT4),
    );
    let mk_op = |op: Oid, proc: Oid, name: &str, collation: Oid| {
        BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef { op, proc, name: name.into(), volatility: Volatility::Immutable, strict: true, collation },
                args: vec![col.clone(), BoundExpr::constant(Datum::Int4(1), TypeId::of(oids::INT4))],
            })),
            TypeId::of(oids::BOOL),
        )
    };
    assert!(is_foreign_expr(&info, &mk_op(96, 65, "=", 0)));
    assert!(is_foreign_expr(&info, &mk_op(96, 65, "=", oids::DEFAULT_COLLATION)));
    assert!(!is_foreign_expr(&info, &mk_op(pgarbor_common::FIRST_NORMAL_OID, 65, "=", 0)));
    assert!(!is_foreign_expr(&info, &mk_op(96, 99999, "=", 0)));
    assert!(!is_foreign_expr(&info, &mk_op(96, 65, "=", 950)));
}

#[test]
fn decode_remote_rows_checks_width_and_applies_remote_styles() {
    use crate::context::{NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_types::context::{DateOrder, IoConfig};
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let rng = std::cell::Cell::new(1u128);
    let mut io = IoConfig::default();
    io.date_order = DateOrder::Mdy;
    let se = SessionEnv::new(env, io, &NoGuc, &NoServices, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let live = [(0usize, TypeId::of(oids::DATE))];
    let dmy = vec![("DateStyle".to_string(), "ISO, DMY".to_string())];
    let rows = decode_remote_rows(&mut cx, 1, &live, 1, vec![vec![Some("15/03/2026".into())]], &dmy).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(cx.se.io.date_order, DateOrder::Mdy, "DateStyle must be restored after decoding");
    let err = decode_remote_rows(&mut cx, 1, &live, 0, vec![], &dmy).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
    let err = decode_remote_rows(&mut cx, 1, &live, 1, vec![vec![]], &dmy).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
}
