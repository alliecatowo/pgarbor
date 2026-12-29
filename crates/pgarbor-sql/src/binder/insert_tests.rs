use super::*;
use pgarbor_catalog::model::GeneratedKind;
use pgarbor_types::TypeId;

fn column(attnum: i16, name: &str, identity: Option<IdentityKind>, generated: bool) -> TargetColumn {
    TargetColumn {
        attnum,
        name: name.to_string(),
        ty: TypeId::INT4,
        dropped: false,
        not_null: false,
        collation: 0,
        default: None,
        identity,
        generated: if generated {
            Some((GeneratedKind::Stored, BoundExpr::bool_const(true)))
        } else {
            None
        },
    }
}

fn table(columns: Vec<TargetColumn>) -> TargetTable {
    TargetTable {
        oid: 16384,
        namespace: 2200,
        schema: "public".to_string(),
        name: "t".to_string(),
        kind: pgarbor_catalog::model::RelKind::Table,
        columns,
        checks: Vec::new(),
        wco: Vec::new(),
        check_as: None,
        requires: Vec::new(),
    }
}

#[test]
fn identity_always_error_text() {
    let e = identity_always_error("id");
    assert_eq!(e.sqlstate.code(), "428C9");
    assert_eq!(e.message, "cannot insert a non-DEFAULT value into column \"id\"");
    assert_eq!(e.detail.as_deref(), Some("Column \"id\" is an identity column defined as GENERATED ALWAYS."));
    assert_eq!(e.hint.as_deref(), Some("Use OVERRIDING SYSTEM VALUE to override."));
}

#[test]
fn generated_column_error_text() {
    let e = generated_column_error("g");
    assert_eq!(e.sqlstate.code(), "428C9");
    assert_eq!(e.message, "cannot insert a non-DEFAULT value into column \"g\"");
    assert_eq!(e.detail.as_deref(), Some("Column \"g\" is a generated column."));
    assert!(e.hint.is_none());
}

#[test]
fn supplied_fate_rules() {
    let always = column(1, "id", Some(IdentityKind::Always), false);
    assert!(supplied_fate(&always, None).is_err());
    assert!(matches!(supplied_fate(&always, Some(Overriding::System)), Ok(SuppliedFate::Keep)));
    assert!(matches!(supplied_fate(&always, Some(Overriding::User)), Ok(SuppliedFate::UseDefault)));
    let generated = column(2, "g", None, true);
    assert!(supplied_fate(&generated, Some(Overriding::System)).is_err());
    let plain = column(3, "v", None, false);
    assert!(matches!(supplied_fate(&plain, None), Ok(SuppliedFate::Keep)));
}

#[test]
fn implicit_list_includes_generated_columns() {
    let t = table(vec![
        column(1, "a", None, false),
        column(2, "b", None, true),
        column(3, "c", Some(IdentityKind::ByDefault), false),
    ]);
    assert_eq!(implicit_column_list(&t), vec![1, 2, 3]);
}

#[test]
fn default_cell_for_overridden_identity() {
    let t = table(vec![column(1, "id", Some(IdentityKind::Always), false)]);
    let cell = BoundExpr::constant(pgarbor_types::Datum::Null, TypeId::INT4);
    let out = bind_value_cell(&t, 1, cell, Some(Overriding::User)).ok();
    assert_eq!(out.map(|e| e.kind), Some(ExprKind::SetToDefault { attnum: 1 }));
}

#[test]
fn view_srf_default_resolution_matches_pg18() {
    use crate::binder::context::{BindContext, BindSession};
    use crate::binder::dispatch::bind_statement;
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, GeneratedSpec, IdentitySpec, SequenceOptions, ViewSpec};
    use pgarbor_catalog::ddl::trigger::TriggerSpec;
    use pgarbor_catalog::model::{Persistence, StoredExpr, Trigger, TriggerEnabled, TriggerEvent, TriggerTiming};
    use pgarbor_catalog::{builtin, testing};
    use pgarbor_types::context::IoConfig;

    let bind = |env: &pgarbor_catalog::CatalogEnv, sql: &str| -> Result<BoundInsert> {
        let stmt = crate::parser::parse_one(sql)?;
        let ctx = BindContext {
            env,
            session: BindSession { database: "pgarbor".into() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        match bind_statement(&stmt, &ctx)?.statement {
            BoundStatement::Insert(ins) => Ok(*ins),
            other => panic!("expected Insert, got {other:?}"),
        }
    };
    let srf_exprs = |ins: &BoundInsert| -> Vec<BoundExpr> {
        let InsertSource::Query(q) = &ins.source else { panic!("expected Query source") };
        let QueryBody::Select(sel) = &q.body else { panic!("expected outer Select") };
        let RangeKind::Subquery { query } = &sel.range_table[0].kind else { panic!("expected derived table") };
        let QueryBody::Select(inner) = &query.body else { panic!("expected inner Select") };
        inner.target_list.iter().map(|t| t.expr.clone()).collect()
    };
    let stored = |sql: &str| StoredExpr {
        sql: sql.into(), depends_on: Vec::new(), generated_aliases: Vec::new(),
        bound: None, casts: Vec::new(), xml_names: Vec::new(), shapes: Vec::new(), null_const: false,
    };
    let view_spec = |name: &str, sql: &str, cols: Vec<ColumnSpec>, check_option: Option<&str>| ViewSpec {
        namespace: builtin::PUBLIC_NAMESPACE,
        name: name.into(),
        owner: 10,
        columns: cols,
        query: stored(sql),
        or_replace: false,
        materialized: false,
        access_method: None,
        tablespace: None,
        populated: true,
        options: Vec::new(),
        check_option: check_option.map(Into::into),
        if_not_exists: false,
    };
    let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
    let (_, env) = testing::run(&mut kv, &env, |txn| {
        let mut id = ColumnSpec::new("id", TypeId::INT4);
        id.default = Some(stored("42"));
        txn.create_table(&CreateTableSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "t".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![id, ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("n", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        let base_cols = || vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("n", TypeId::INT4)];
        txn.create_view(&view_spec("v", "SELECT id, x, n FROM public.t WHERE x > 0", base_cols(), Some("local")))?;
        let v1_oid = txn.create_view(&view_spec("v1", "SELECT id, x, n FROM public.t", base_cols(), None))?.expect("v1");
        txn.set_column_default(v1_oid, "id", Some(stored("77")))?;
        txn.create_view(&view_spec("v2", "SELECT id, x, n FROM public.v1", base_cols(), None))?;
        let v_trig = txn.create_view(&view_spec("v_trig", "SELECT id, x, n FROM public.t", base_cols(), None))?.expect("v_trig");
        txn.create_trigger(&TriggerSpec {
            trigger: Trigger {
                oid: 0, relation: v_trig, function: 0, name: "tr_ins".into(),
                events: vec![TriggerEvent::Insert], timing: TriggerTiming::InsteadOf, row: true,
                columns: Vec::new(), args: Vec::new(), when: None, old_table: None, new_table: None,
                constraint: 0, constraint_relation: 0, deferrable: false, initially_deferred: false,
                enabled: TriggerEnabled::Origin, parent: 0,
            },
            columns: Vec::new(), constraint_trigger: false, or_replace: false,
        })?;
        let v_trig_def = txn.create_view(&view_spec("v_trig_def", "SELECT id, x, n FROM public.t", base_cols(), None))?.expect("v_trig_def");
        txn.set_column_default(v_trig_def, "id", Some(stored("55")))?;
        txn.create_trigger(&TriggerSpec {
            trigger: Trigger {
                oid: 0, relation: v_trig_def, function: 0, name: "tr_ins_def".into(),
                events: vec![TriggerEvent::Insert], timing: TriggerTiming::InsteadOf, row: true,
                columns: Vec::new(), args: Vec::new(), when: None, old_table: None, new_table: None,
                constraint: 0, constraint_relation: 0, deferrable: false, initially_deferred: false,
                enabled: TriggerEnabled::Origin, parent: 0,
            },
            columns: Vec::new(), constraint_trigger: false, or_replace: false,
        })?;
        txn.create_view(&view_spec("v_expr", "SELECT id + 1 AS idp1, x FROM public.t", vec![ColumnSpec::new("idp1", TypeId::INT4), ColumnSpec::new("x", TypeId::INT4)], None))?;
        let mut gid = ColumnSpec::new("id", TypeId::INT4);
        gid.not_null = Some(None);
        gid.identity = Some(IdentitySpec { kind: IdentityKind::Always, options: SequenceOptions::default(), sequence_name: None });
        let mut gg = ColumnSpec::new("g", TypeId::INT4);
        gg.generated = Some(GeneratedSpec { kind: GeneratedKind::Stored, expr: stored("x * 2") });
        txn.create_table(&CreateTableSpec {
            namespace: builtin::PUBLIC_NAMESPACE,
            name: "tg".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![gid, gg, ColumnSpec::new("x", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        })?;
        let gcols = || vec![ColumnSpec::new("id", TypeId::INT4), ColumnSpec::new("g", TypeId::INT4), ColumnSpec::new("x", TypeId::INT4)];
        let vg1 = txn.create_view(&view_spec("vg1", "SELECT id, g, x FROM public.tg", gcols(), None))?.expect("vg1");
        txn.set_column_default(vg1, "id", Some(stored("99")))?;
        txn.create_view(&view_spec("vg2", "SELECT id, g, x FROM public.vg1", gcols(), None))?;
        txn.create_view(&view_spec("vg", "SELECT id, g, x FROM public.tg", gcols(), None))?;
        Ok(())
    }).expect("ddl");

    // Auto-updatable view: base default 42, coerced NULL, WCO preserved.
    let ins = bind(&env, "INSERT INTO v (id, x, n) VALUES (DEFAULT, generate_series(1, 2), DEFAULT)").expect("v");
    let exprs = srf_exprs(&ins);
    assert_eq!(exprs[0].kind, ExprKind::Const(pgarbor_types::Datum::Int4(42)));
    assert!(exprs[2].is_null_const());
    assert_eq!(ins.target.kind, RelKind::Table);
    assert!(!ins.target.wco.is_empty());

    // Nested view: v1 default 77 overrides base default 42.
    let ins = bind(&env, "INSERT INTO v2 (id, x, n) VALUES (DEFAULT, generate_series(1, 2), DEFAULT)").expect("v2");
    assert_eq!(srf_exprs(&ins)[0].kind, ExprKind::Const(pgarbor_types::Datum::Int4(77)));

    // INSTEAD OF INSERT trigger: view stays target; no base default inheritance.
    let ins = bind(&env, "INSERT INTO v_trig (id, x, n) VALUES (DEFAULT, generate_series(1, 2), DEFAULT)").expect("v_trig");
    assert_eq!(ins.target.kind, RelKind::View);
    assert!(srf_exprs(&ins)[0].is_null_const());

    // INSTEAD OF INSERT trigger with own view default: uses view default 55.
    let ins = bind(&env, "INSERT INTO v_trig_def (id, x, n) VALUES (DEFAULT, generate_series(1, 2), DEFAULT)").expect("v_trig_def");
    assert_eq!(srf_exprs(&ins)[0].kind, ExprKind::Const(pgarbor_types::Datum::Int4(55)));

    // Non-updatable expression column rejected by view_dml rewriter.
    let err = bind(&env, "INSERT INTO v_expr (idp1, x) VALUES (DEFAULT, generate_series(1, 2))").expect_err("v_expr");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.message, "cannot insert into column \"idp1\" of view \"v_expr\"");

    // Base GENERATED ALWAYS identity & generated stored column: DEFAULT omitted from ins.columns.
    let ins = bind(&env, "INSERT INTO vg (id, g, x) VALUES (DEFAULT, DEFAULT, generate_series(1, 2))").expect("vg");
    assert_eq!(ins.columns, vec![3]);
    let err = bind(&env, "INSERT INTO vg (id, x) VALUES (10, generate_series(1, 2))").expect_err("vg non-default");
    assert_eq!(err.sqlstate.code(), "428C9");

    // Nested view default targeting GENERATED ALWAYS identity is rejected (428C9) unless OVERRIDING SYSTEM VALUE.
    let err = bind(&env, "INSERT INTO vg2 (id, x) VALUES (DEFAULT, generate_series(1, 2))").expect_err("vg2");
    assert_eq!(err.sqlstate.code(), "428C9");
    let ins = bind(&env, "INSERT INTO vg2 (id, x) OVERRIDING SYSTEM VALUE VALUES (DEFAULT, generate_series(1, 2))").expect("vg2 override");
    assert_eq!(srf_exprs(&ins)[0].kind, ExprKind::Const(pgarbor_types::Datum::Int4(99)));
}
