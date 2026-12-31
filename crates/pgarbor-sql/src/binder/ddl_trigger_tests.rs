use super::*;
use super::super::context::{BindContext, BindSession};
use super::super::scope::system_attnum;
use pgarbor_catalog::builtin::PUBLIC_NAMESPACE;
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, OnCommitAction};
use pgarbor_catalog::model::{Persistence, ReplicaIdentity, SYSTEM_COLUMNS};
use pgarbor_catalog::testing;
use pgarbor_types::{IoConfig, TypeId};
use crate::source::SourceMap;

fn dummy_rel() -> Relation {
    Relation {
        oid: 16384,
        name: "t".into(),
        namespace: 2200,
        kind: RelKind::Table,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: OnCommitAction::PreserveRows,
        columns: Vec::new(),
        filenode: 0,
        rowtype: 0,
        array_type: 0,
        array_type_name: None,
        options: Vec::new(),
        acl: None,
        replica_identity: ReplicaIdentity::Default,
        row_security: false,
        force_row_security: false,
        view: None,
        partition_key: None,
        partition_of: None,
        detach_pending: false,
        inherits: Vec::new(),
        of_type: None,
        access_method: 0,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        toast: None,
        had_subclass: false,
        had_index: false,
        tablespace: 0,
        system_acls: Vec::new(),
        had_trigger: false,
    }
}

fn trigger(timing: TriggerTiming, events: Vec<TriggerEvent>, row: bool) -> CreateTrigger {
    CreateTrigger {
        or_replace: false,
        name: Ident::new("tr"),
        timing,
        events,
        columns: Vec::new(),
        table: ObjectName::from(vec![Ident::new("t")]),
        constraint: None,
        transitions: Vec::new(),
        row,
        when: None,
        function: ObjectName::from(vec![Ident::new("f")]),
        args: Vec::new(),
    }
}

fn col(rt_index: u32, attnum: i16) -> ColumnRef {
    ColumnRef { levels_up: 0, rt_index, attnum, pos: 0 }
}

#[test]
fn check_when_variable_matches_pg18_system_column_rules() {
    let rel = dummy_rel();
    let ctid = system_attnum("ctid").unwrap();
    let tableoid = system_attnum("tableoid").unwrap();

    let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &col(NEW_ROW, ctid)).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "BEFORE trigger's WHEN condition cannot reference NEW system columns");

    let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &col(NEW_ROW, tableoid)).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "BEFORE trigger's WHEN condition cannot reference NEW system columns");

    let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &col(OLD_ROW, ctid)).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_OBJECT_DEFINITION);
    assert_eq!(err.message, "INSERT trigger's WHEN condition cannot reference OLD values");

    let err = check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Delete], true), &col(NEW_ROW, ctid)).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_OBJECT_DEFINITION);
    assert_eq!(err.message, "DELETE trigger's WHEN condition cannot reference NEW values");

    // PG 18.7 trigger.c:626 allows system columns on OLD and non-BEFORE NEW rows.
    for name in ["ctid", "xmin", "cmin", "xmax", "cmax", "tableoid"] {
        let attnum = system_attnum(name).unwrap();
        assert!(check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Update], true), &col(OLD_ROW, attnum)).is_ok());
        assert!(check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Delete], true), &col(OLD_ROW, attnum)).is_ok());
        assert!(check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Insert], true), &col(NEW_ROW, attnum)).is_ok());
        assert!(check_when_variable(&rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Update], true), &col(NEW_ROW, attnum)).is_ok());
        let err = check_when_variable(&rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Update], true), &col(NEW_ROW, attnum)).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "BEFORE trigger's WHEN condition cannot reference NEW system columns");
    }
}

#[test]
fn trigger_sys_cols_matches_catalog_system_columns() {
    assert_eq!(TRIGGER_SYS_COLS.len(), SYSTEM_COLUMNS.len());
    for attnum in TRIGGER_SYS_COLS {
        assert!(SYSTEM_COLUMNS.iter().any(|(a, _)| *a == attnum), "missing attnum {attnum}");
    }
}

#[test]
fn bind_trigger_condition_and_reprint_system_columns() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut table_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: "tr_sys_t".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        table_oid = t.create_table(&spec)?.unwrap().table;
        Ok(())
    })?;
    let rel = env.snapshot().relation(table_oid).unwrap().clone();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let width = rel.columns.len() as u32;
    for (idx, name) in ["ctid", "xmin", "cmin", "xmax", "cmax", "tableoid"].iter().enumerate() {
        for (prefix, base) in [("old", 2 * width), ("new", 2 * width + TRIGGER_SYS_COLS.len() as u32)] {
            let sql = format!("{prefix}.{name}");
            let src = SourceMap::new(&sql);
            let mut binder = Binder::new(&ctx, &src);
            let stored = StoredExpr {
                sql: sql.clone(),
                bound: None,
                depends_on: Vec::new(),
                casts: Vec::new(),
                xml_names: Vec::new(),
                shapes: Vec::new(),
                generated_aliases: Vec::new(),
                null_const: false,
            };
            let bound = bind_trigger_condition(&mut binder, &stored, table_oid)?;
            assert!(matches!(bound.kind, ExprKind::InputRef(slot) if slot == base + idx as u32), "{sql} -> {:?}", bound.kind);
            let reprinted = reprint_condition(&mut binder, &env, &sql, &rel, None, DeparseOptions::default())?;
            assert_eq!(reprinted, sql);
        }
    }
    // Full bind_when acceptance for OLD / AFTER NEW and 0A000 rejection for BEFORE NEW.
    let parse = |sql: &str| crate::parser::parse_expr_text(sql).unwrap();
    let src = SourceMap::new("");
    let mut binder = Binder::new(&ctx, &src);
    let stored = bind_when(&mut binder, &rel, &trigger(TriggerTiming::After, vec![TriggerEvent::Update], true), &parse("old.ctid <> new.ctid"))?;
    assert_eq!(stored.sql, "(old.ctid <> new.ctid)");
    let stored_xmin = bind_when(&mut binder, &rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Update], true), &parse("old.xmin = '1'::xid"))?;
    assert!(stored_xmin.sql.contains("old.xmin"));
    let err = bind_when(&mut binder, &rel, &trigger(TriggerTiming::Before, vec![TriggerEvent::Insert], true), &parse("new.ctid IS NULL")).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "BEFORE trigger's WHEN condition cannot reference NEW system columns");
    Ok(())
}
