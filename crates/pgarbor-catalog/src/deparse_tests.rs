use super::*;
use crate::index_am;
use crate::model::*;
use crate::printer::{PrintStyle, TextOwner};
use std::sync::Arc;

/// A printer of a session that cannot bind what is stored.
#[derive(Debug)]
struct Unbound;

impl crate::printer::DefinitionPrinter for Unbound {
    fn print(&self, _: &CatalogEnv, _: TextOwner<'_>, _: &StoredExpr, _: PrintStyle) -> Result<String> {
        Err(PgError::internal("does not bind"))
    }
    fn restyle(&self, _: &CatalogEnv, _: Oid, _: &str, _: PrintStyle) -> Result<String> {
        Err(PgError::internal("does not bind"))
    }
    fn print_rule(&self, _: &CatalogEnv, _: Oid, _: &crate::model::Rule, _: PrintStyle) -> Result<crate::model::Rule> {
        Err(PgError::internal("does not bind"))
    }
}

/// PG: f(x integer DEFAULT 1) has identity arguments `x integer` and result `integer`.
#[test]
fn signatures_without_defaults_do_not_print_them() -> Result<()> {
    let oid: Oid = 16384;
    let function: Function = serde_json::from_value(serde_json::json!({
        "oid": oid, "name": "f", "namespace": 2200, "owner": 10, "kind": FuncKind::Function, "language": 14,
        "args": [FuncArg { name: "x".into(), type_oid: 23, mode: ArgMode::In,
            default: Some(StoredExpr { sql: "pg_catalog.abs(1)".into(), ..StoredExpr::default() }) }],
        "ret": 23, "retset": false, "volatility": crate::model::FuncVolatility::Volatile, "strict": false,
        "cost": 100.0, "rows": 0.0, "body": "SELECT x",
    }))
    .map_err(|e| PgError::internal(e.to_string()))?;
    let mut data = crate::data::CatalogData::default();
    data.functions.insert(oid, function.into());
    let snap = crate::snapshot::CatalogSnapshot::from_parts(Default::default(), data, Default::default());
    let env = CatalogEnv::new(snap, &Default::default(), 10)?.with_printer(Arc::new(Unbound));
    assert_eq!(function_identity_arguments(&env, oid)?.as_deref(), Some("x integer"));
    assert_eq!(function_result(&env, oid)?.as_deref(), Some("integer"));
    assert!(function_arguments(&env, oid).is_err());
    Ok(())
}

#[test]
fn index_expr_key_text_wraps_non_function_expressions() {
    assert_eq!(index_expr_key_text("lower(name)"), "lower(name)");
    assert_eq!(index_expr_key_text("1"), "(1)");
    assert_eq!(index_expr_key_text("f1 || f2"), "(f1 || f2)");
    assert_eq!(index_expr_key_text("now()::text"), "(now()::text)");
    assert_eq!(index_expr_detail_text("(f1 || f2)"), "(f1 || f2)");
    assert_eq!(index_expr_detail_text("(a) || (b)"), "((a) || (b))");
    // The pretty text of a cast of a column has no parentheses around the column (PG regress constraints).
    assert_eq!(index_expr_detail_text("c2::circle"), "(c2::circle)");
}

#[test]
fn function_detection() {
    assert!(looks_like_function("lower(b)"));
    assert!(looks_like_function("pg_catalog.lower(b)"));
    assert!(looks_like_function("coalesce(a, ')')"));
    assert!(!looks_like_function("(a + 1)"));
    assert!(!looks_like_function("lower(a) || lower(b)"));
    assert!(!looks_like_function("lower(a)::text"));
    assert!(!looks_like_function("a"));
}

#[test]
fn printf_g() {
    assert_eq!(fmt_g(100.0), "100");
    assert_eq!(fmt_g(0.5), "0.5");
    assert_eq!(fmt_g(1000000.0), "1e+06");
    assert_eq!(fmt_g(123456.0), "123456");
    assert_eq!(fmt_g(0.0001), "0.0001");
    assert_eq!(fmt_g(0.00001), "1e-05");
    assert_eq!(fmt_g(2.5), "2.5");
}

#[test]
fn reloptions_and_literals() {
    let o = vec!["fillfactor=50".to_string(), "deduplicate_items=off".to_string()];
    assert_eq!(flatten_reloptions(&o).unwrap().unwrap(), "fillfactor='50', deduplicate_items='off'");
    assert!(flatten_reloptions(&[]).unwrap().is_none());
    let mut s = String::new();
    simple_quote_literal(&mut s, "a'b\\c");
    assert_eq!(s, "'a''b\\c'");
}

#[test]
fn splitting() {
    assert_eq!(split_top_level("1, 'a,b', f(1,2)"), vec!["1", "'a,b'", "f(1,2)"]);
    assert!(split_top_level("").is_empty());
}

#[test]
fn default_opclasses() {
    let env = CatalogEnv::with_default_path(crate::snapshot::CatalogSnapshot::builtin_only().unwrap());
    // int4_ops (1978) is the default btree class for integer; text_pattern_ops is not for text.
    assert_eq!(index_am::default_opclass(&env, 23, IndexMethod::Btree), Some(1978));
    assert_eq!(
        index_am::default_opclass(&env, 1043, IndexMethod::Btree),
        index_am::default_opclass(&env, 25, IndexMethod::Btree)
    );
    let mut s = String::new();
    append_opclass(&env, 1978, 23, IndexMethod::Btree.am_oid(), &mut s).unwrap();
    assert_eq!(s, "");
}

#[test]
fn function_definition_text() {
    let mut data = crate::data::CatalogData::default();
    data.insert(CatalogObject::Namespace(Namespace { oid: 50000, name: "zz_cat".into(), owner: 10, acl: None }));
    data.insert(CatalogObject::Function(Function {
        probin: None,
        oid: 50001,
        name: "f".into(),
        namespace: 50000,
        owner: 10,
        kind: FuncKind::Function,
        language: builtin::LANG_SQL,
        args: vec![FuncArg { name: "a".into(), type_oid: 23, mode: ArgMode::In, default: None }],
        ret: 23,
        retset: false,
        volatility: FuncVolatility::Volatile,
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel: b'u',
        cost: 100.0,
        rows: 0.0,
        body: "select a".into(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
    }));
    data.insert(CatalogObject::Function(Function {
        probin: None,
        oid: 50002,
        name: "pr".into(),
        namespace: 50000,
        owner: 10,
        kind: FuncKind::Procedure,
        language: builtin::LANG_SQL,
        args: vec![FuncArg { name: "x".into(), type_oid: 23, mode: ArgMode::In, default: None }],
        ret: 2278,
        retset: false,
        volatility: FuncVolatility::Volatile,
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel: b'u',
        cost: 100.0,
        rows: 0.0,
        body: "select 1".into(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
    }));
    let snap = crate::snapshot::CatalogSnapshot::build(crate::persist::CatalogVersion::ZERO, data).unwrap();
    let env = CatalogEnv::with_default_path(snap);
    assert_eq!(
        functiondef(&env, 50001).unwrap().unwrap(),
        "CREATE OR REPLACE FUNCTION zz_cat.f(a integer)\n RETURNS integer\n LANGUAGE sql\nAS $function$select a$function$\n"
    );
    assert_eq!(
        functiondef(&env, 50002).unwrap().unwrap(),
        "CREATE OR REPLACE PROCEDURE zz_cat.pr(IN x integer)\n LANGUAGE sql\nAS $procedure$select 1$procedure$\n"
    );
    assert_eq!(function_result(&env, 50002).unwrap(), None);
    assert_eq!(function_result(&env, 50001).unwrap().as_deref(), Some("integer"));
    assert_eq!(function_arguments(&env, 50001).unwrap().as_deref(), Some("a integer"));
    assert_eq!(functiondef(&env, 99999999).unwrap(), None);
}

#[test]
fn triggerdef_orders_events_and_qualifies_names_like_postgres() {
    use crate::model::object::{Trigger, TriggerEvent};
    let mut data = crate::data::CatalogData::default();
    data.insert(CatalogObject::Namespace(Namespace { oid: 2200, name: "public".into(), owner: 6171, acl: None }));
    data.insert(CatalogObject::Namespace(Namespace { oid: 50000, name: "zz_cat".into(), owner: 10, acl: None }));
    // Table `zz_cat.t` is outside the search path, so its name is qualified; trigger function `public.f`.
    data.insert(CatalogObject::Relation(relation_fixture(50010, "t", 50000)));
    data.insert(CatalogObject::Function(trigger_fn_fixture(50020)));
    let trigger = Trigger {
        oid: 50030,
        relation: 50010,
        function: 50020,
        name: "Tg 2".into(),
        events: vec![TriggerEvent::Update, TriggerEvent::Insert],
        timing: crate::model::object::TriggerTiming::Before,
        row: true,
        columns: Vec::new(),
        args: Vec::new(),
        when: None,
        old_table: None,
        new_table: None,
        constraint: 0,
        constraint_relation: 0,
        enabled: Default::default(),
        parent: 0,
        deferrable: false,
        initially_deferred: false,
    };
    data.insert(CatalogObject::Trigger(trigger.clone()));
    data.insert(CatalogObject::Relation(relation_fixture(50011, "visible", 2200)));
    data.insert(CatalogObject::Trigger(Trigger {
        oid: 50031,
        relation: 50011,
        name: "tg".into(),
        events: vec![TriggerEvent::Insert],
        ..trigger
    }));
    let snap = crate::snapshot::CatalogSnapshot::build(crate::persist::CatalogVersion::ZERO, data).unwrap();
    let env = CatalogEnv::with_default_path(snap);
    assert_eq!(
        triggerdef(&env, 50030, false).unwrap().as_deref(),
        Some("CREATE TRIGGER \"Tg 2\" BEFORE INSERT OR UPDATE ON zz_cat.t FOR EACH ROW EXECUTE FUNCTION f()")
    );
    assert_eq!(triggerdef(&env, 50030, true).unwrap(), triggerdef(&env, 50030, false).unwrap());
    assert_eq!(triggerdef(&env, 50031, true).unwrap().as_deref(),
        Some("CREATE TRIGGER tg BEFORE INSERT ON visible FOR EACH ROW EXECUTE FUNCTION f()"));
    assert_eq!(triggerdef(&env, 50031, false).unwrap().as_deref(),
        Some("CREATE TRIGGER tg BEFORE INSERT ON public.visible FOR EACH ROW EXECUTE FUNCTION f()"));
    assert_eq!(triggerdef(&env, 99999999, false).unwrap(), None);
}

fn relation_fixture(oid: Oid, name: &str, namespace: Oid) -> Relation {
    Relation { filenode: 0,
        tablespace: 0,
        detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
        oid,
        name: name.into(),
        namespace,
        kind: RelKind::Table,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: Default::default(),
        columns: Vec::new(),
        rowtype: oid + 1,
        array_type: 0,
        array_type_name: None,
        options: vec![],
        acl: None,
        replica_identity: ReplicaIdentity::Default,
        of_type: None,
        access_method: 0,
        row_security: false,
        force_row_security: false,
        toast: None,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        view: None,
        partition_key: None,
        partition_of: None,
        inherits: vec![],
    }
}

fn trigger_fn_fixture(oid: Oid) -> Function {
    Function {
        probin: None,
        oid,
        name: "f".into(),
        namespace: 2200,
        owner: 10,
        kind: FuncKind::Function,
        language: builtin::LANG_SQL,
        args: Vec::new(),
        ret: pgarbor_types::oids::TRIGGER,
        retset: false,
        volatility: FuncVolatility::Volatile,
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel: b'u',
        cost: 100.0,
        rows: 0.0,
        body: "begin return new; end".into(),
        sql_body: None,
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
        extensions: Vec::new(),
    }
}
