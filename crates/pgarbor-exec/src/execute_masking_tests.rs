use super::*;
use crate::context::{MaskConfig, NoGuc, NoServices, SessionEnv};
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
use pgarbor_catalog::masking::{MaskContext, MaskPolicy, MaskRegistry, MaskRule};
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_common::SqlState;
use pgarbor_plan::plan::{ColumnDesc, NodeKind, Plan, PlanNode, ResultNode};
use pgarbor_types::{Datum, IoConfig, TypeId};
use std::cell::Cell;
use std::rc::Rc;

fn setup_users() -> (crate::memtxn::MemTxn, pgarbor_catalog::CatalogEnv, Vec<ColumnDesc>) {
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "users".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![
            ColumnSpec::new("id", TypeId::INT4),
            ColumnSpec::new("email", TypeId::TEXT),
            ColumnSpec::new("secret", TypeId::TEXT),
            ColumnSpec::new("note", TypeId::TEXT),
        ],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ())).expect("create users");
    let oid = env.snapshot().user_relations().find(|r| r.name == "users").expect("users").oid;
    let desc = vec![
        ColumnDesc { name: "id".into(), type_id: TypeId::INT4, table_oid: oid, column_attnum: 1 },
        ColumnDesc { name: "email".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 2 },
        ColumnDesc { name: "secret".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 3 },
        ColumnDesc { name: "note".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 4 },
        ColumnDesc { name: "expr".into(), type_id: TypeId::TEXT, table_oid: 0, column_attnum: 0 },
    ];
    (crate::memtxn::MemTxn::new(), env, desc)
}

fn plan_for(desc: Vec<ColumnDesc>, row: Vec<pgarbor_sql::ir::BoundExpr>) -> Plan {
    let root = PlanNode::new(
        NodeKind::Result(ResultNode { exprs: row, one_time_filter: None, unscanned: Vec::new() }),
        Vec::new(),
    );
    Plan {
        kind: PlanKind::Select,
        root,
        subplans: Vec::new(),
        ctes: Vec::new(),
        output: desc,
        param_types: Vec::new(),
        view_access: Vec::new(),
        depends_on_role: false,
        deps: Default::default(),
        unscanned: Vec::new(),
        partitioned: Vec::new(),
        catalog_version: pgarbor_catalog::CatalogVersion::ZERO,
    }
}

fn sample_row(email: Option<&str>) -> Vec<pgarbor_sql::ir::BoundExpr> {
    use pgarbor_sql::ir::BoundExpr;
    let text = |s: Option<&str>| match s {
        Some(v) => BoundExpr::constant(Datum::Text(v.to_string()), TypeId::TEXT),
        None => BoundExpr::null(TypeId::TEXT),
    };
    vec![
        BoundExpr::constant(Datum::Int4(42), TypeId::INT4),
        text(email),
        text(Some("top-secret")),
        text(Some("keep-me")),
        text(Some("computed")),
    ]
}

#[test]
fn execute_plan_leaves_rows_unchanged_without_mask_config() {
    let (mut kv, env, desc) = setup_users();
    let guc = NoGuc;
    let svc = NoServices;
    let rng = Cell::new(1);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &svc, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut kv, se);
    let plan = plan_for(desc, sample_row(Some("alice@example.com")));
    let ExecResult::Rows { rows, .. } = execute_plan(&plan, &mut cx).expect("execute") else {
        panic!("expected rows");
    };
    assert_eq!(
        rows,
        vec![vec![
            Datum::Int4(42),
            Datum::Text("alice@example.com".into()),
            Datum::Text("top-secret".into()),
            Datum::Text("keep-me".into()),
            Datum::Text("computed".into()),
        ]]
    );
}

#[test]
fn execute_plan_masks_deterministically_preserves_nulls_and_checks_empty_salt() {
    let (mut kv, env, desc) = setup_users();
    let mut reg = MaskRegistry::new();
    reg.register(
        MaskPolicy::new("public", "users", "email", MaskRule::SaltedEmail)
            .with_exempt_role("admin"),
    );
    reg.register(MaskPolicy::new("public", "users", "secret", MaskRule::Redact));
    reg.register(MaskPolicy::new("public", "users", "note", MaskRule::Keep));
    reg.register(MaskPolicy::new("public", "users", "id", MaskRule::Keep));

    let guc = NoGuc;
    let svc = NoServices;
    let rng = Cell::new(1);
    let cfg = MaskConfig {
        registry: reg.clone(),
        role: "analyst".into(),
        branch: "main".into(),
        salt: b"exec-salt".to_vec(),
    };
    let expected_email = reg
        .apply_column_salted_checked(
            "public",
            "users",
            "email",
            MaskContext::new("analyst", "main", b"exec-salt"),
            Some("alice@example.com"),
        )
        .unwrap()
        .unwrap();

    let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &svc, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut kv, se);
    cx.stmt.masking = Some(Rc::new(cfg.clone()));

    let plan = plan_for(desc.clone(), sample_row(Some("alice@example.com")));
    let ExecResult::Rows { rows, .. } = execute_plan(&plan, &mut cx).expect("masked") else {
        panic!("expected rows");
    };
    assert_eq!(rows[0][0], Datum::Int4(42));
    assert_eq!(rows[0][1], Datum::Text(expected_email.clone()));
    assert_eq!(rows[0][2], Datum::Text("[REDACTED]".into()));
    assert_eq!(rows[0][3], Datum::Text("keep-me".into()));
    assert_eq!(rows[0][4], Datum::Text("computed".into()));

    // NULL value stays NULL (not turned into a token).
    let null_plan = plan_for(desc.clone(), sample_row(None));
    let ExecResult::Rows { rows: null_rows, .. } = execute_plan(&null_plan, &mut cx).expect("null row") else {
        panic!("expected rows");
    };
    assert_eq!(null_rows[0][1], Datum::Null);

    // Exempt role sees plaintext even with empty salt.
    cx.stmt.masking = Some(Rc::new(MaskConfig {
        registry: reg.clone(),
        role: "admin".into(),
        branch: "main".into(),
        salt: Vec::new(),
    }));
    let ExecResult::Rows { rows: admin_rows, .. } = execute_plan(&plan, &mut cx).expect("admin") else {
        panic!("expected rows");
    };
    assert_eq!(admin_rows[0][1], Datum::Text("alice@example.com".into()));

    // Empty salt on non-exempt keyed rule returns 22023 (including on NULL).
    cx.stmt.masking = Some(Rc::new(MaskConfig {
        registry: reg,
        role: "analyst".into(),
        branch: "main".into(),
        salt: Vec::new(),
    }));
    let err = execute_plan(&plan, &mut cx).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    let null_err = execute_plan(&plan, &mut cx).unwrap_err();
    assert_eq!(null_err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn masking_enforces_type_contract_and_validates_on_zero_rows() {
    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "typed_mask".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![
            ColumnSpec::new("id", TypeId::INT4),
            ColumnSpec::new("ch", TypeId::new(pgarbor_types::oids::CHAR, -1)),
            ColumnSpec::new("txt", TypeId::TEXT),
        ],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ())).expect("create");
    let oid = env.snapshot().user_relations().find(|r| r.name == "typed_mask").expect("typed_mask").oid;
    let desc = vec![
        ColumnDesc { name: "id".into(), type_id: TypeId::INT4, table_oid: oid, column_attnum: 1 },
        ColumnDesc { name: "ch".into(), type_id: TypeId::new(pgarbor_types::oids::CHAR, -1), table_oid: oid, column_attnum: 2 },
        ColumnDesc { name: "txt".into(), type_id: TypeId::TEXT, table_oid: oid, column_attnum: 3 },
    ];
    let mut kv = crate::memtxn::MemTxn::new();
    let (guc, svc, rng) = (NoGuc, NoServices, Cell::new(1));
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &svc, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut kv, se);
    let row_plan = plan_for(
        desc.clone(),
        vec![
            pgarbor_sql::ir::BoundExpr::constant(Datum::Int4(7), TypeId::INT4),
            pgarbor_sql::ir::BoundExpr::constant(Datum::Char(b'x'), TypeId::new(pgarbor_types::oids::CHAR, -1)),
            pgarbor_sql::ir::BoundExpr::constant(Datum::Text("hi".into()), TypeId::TEXT),
        ],
    );

    // Nullify works on INT4.
    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "typed_mask", "id", MaskRule::Nullify));
    cx.stmt.masking = Some(Rc::new(MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: Vec::new() }));
    let ExecResult::Rows { rows, .. } = execute_plan(&row_plan, &mut cx).expect("nullify int4") else { panic!("rows") };
    assert_eq!(rows[0][0], Datum::Null);
    assert_eq!(rows[0][2], Datum::Text("hi".into()));

    // Text-producing rule on INT4 -> 42804 (even on 0 rows).
    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "typed_mask", "id", MaskRule::Redact));
    let cfg = MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: b"s".to_vec() };
    assert_eq!(apply_result_masking(&cfg, &desc, &mut [], &cx).unwrap_err().sqlstate, SqlState::DATATYPE_MISMATCH);

    // Text-producing rule on "char" (OID 18) -> 42804.
    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "typed_mask", "ch", MaskRule::Redact));
    let cfg = MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: b"s".to_vec() };
    assert_eq!(apply_result_masking(&cfg, &desc, &mut [], &cx).unwrap_err().sqlstate, SqlState::DATATYPE_MISMATCH);

    // Empty salt on keyed TEXT policy fails with 22023 even with 0 rows.
    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "typed_mask", "txt", MaskRule::SaltedHash));
    let cfg = MaskConfig { registry: reg, role: "a".into(), branch: "main".into(), salt: Vec::new() };
    assert_eq!(apply_result_masking(&cfg, &desc, &mut [], &cx).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn masking_allows_citext_base_type() {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let citext_oid = 25000;
    let mut data = env.snapshot().data().clone();
    data.types.insert(
        citext_oid,
        pgarbor_catalog::model::TypeObj {
            oid: citext_oid,
            name: "citext".into(),
            namespace: 2200,
            owner: 10,
            array_type: 0,
            array_type_name: None,
            def: pgarbor_catalog::model::TypeDef::Base(Box::new(pgarbor_catalog::model::BaseTypeDef {
                input: 0,
                output: 0,
                receive: 0,
                send: 0,
                input_symbol: "textin".into(),
                output_symbol: "textout".into(),
                receive_symbol: "textrecv".into(),
                send_symbol: "textsend".into(),
                typmod_in: 0,
                typmod_out: 0,
                analyze: 0,
                subscript: 0,
                len: -1,
                byval: false,
                category: b'S',
                preferred: false,
                delim: b',',
                elem: 0,
                align: b'i',
                storage: b'x',
                collation: 100,
                default: None,
            })),
            acl: None,
        },
    );
    let snap = pgarbor_catalog::CatalogSnapshot::build(env.snapshot().version(), data).expect("build snap");
    assert!(is_text_base_type(&snap, citext_oid));
    assert!(!is_text_base_type(&snap, pgarbor_types::oids::CHAR));
    assert!(!is_text_base_type(&snap, pgarbor_types::oids::INT4));
}
