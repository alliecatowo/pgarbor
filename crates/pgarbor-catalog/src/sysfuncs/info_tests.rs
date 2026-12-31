use super::*;
use super::info_def::split_top_level_commas;
use crate::session::NullSessionInfo;
use crate::testing;
use pgarbor_types::{catalog_data, IoConfig};

fn run(name: &str, args: &[Datum]) -> Result<Datum> {
    let (_kv, env) = testing::bootstrapped()?;
    let proc = catalog_data::procs_named(name)
        .next()
        .ok_or_else(|| PgError::internal(format!("no builtin proc {name}")))?;
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = CatalogCallCtx { env: &env, session: &session, io_config: &io };
    call(&ctx, proc, args)
}

#[test]
fn get_expr_returns_first_argument() {
    let d = run("pg_get_expr", &[Datum::text("(a > 0)"), Datum::Oid(1259)]).unwrap();
    assert_eq!(d, Datum::text("(a > 0)"));
    assert_eq!(run("pg_get_expr", &[Datum::text("(a > 0)"), Datum::Oid(999_999)]).unwrap(), Datum::Null);
    assert_eq!(run("pg_get_expr", &[Datum::Null, Datum::Oid(1259)]).unwrap(), Datum::Null);
}

#[test]
fn relation_is_publishable_skips_catalogs_and_unknown_oids() {
    // pg_class is a system catalog: never publishable. An OID with no pg_class row is NULL.
    assert_eq!(run("pg_relation_is_publishable", &[Datum::Oid(1259)]).unwrap(), Datum::Bool(false));
    assert_eq!(run("pg_relation_is_publishable", &[Datum::Oid(999_999)]).unwrap(), Datum::Null);
    assert_eq!(run("pg_relation_is_publishable", &[Datum::Null]).unwrap(), Datum::Null);
}

#[test]
fn userbyid() {
    assert_eq!(run("pg_get_userbyid", &[Datum::Oid(10)]).unwrap(), Datum::text("postgres"));
    assert_eq!(run("pg_get_userbyid", &[Datum::Oid(999999)]).unwrap(), Datum::text("unknown (OID=999999)"));
    assert_eq!(run("pg_get_userbyid", &[Datum::Null]).unwrap(), Datum::Null);
}

#[test]
fn stubs_return_null() {
    assert_eq!(run("pg_get_triggerdef", &[Datum::Oid(12345)]).unwrap(), Datum::Null);
    assert_eq!(run("pg_get_partition_constraintdef", &[Datum::Oid(1259)]).unwrap(), Datum::Null);
    assert_eq!(run("pg_get_statisticsobjdef", &[Datum::Oid(1)]).unwrap(), Datum::Null);
}

#[test]
fn unknown_catalog_name_gives_null_description() {
    let d = run("obj_description", &[Datum::Oid(1), Datum::text("no_such_catalog")]).unwrap();
    assert_eq!(d, Datum::Null);
    let d = run("col_description", &[Datum::Oid(999999), Datum::Int4(1)]).unwrap();
    assert_eq!(d, Datum::Null);
    let d = run("shobj_description", &[Datum::Oid(1), Datum::text("pg_class")]).unwrap();
    assert_eq!(d, Datum::Null);
}

#[test]
fn unsupported_class_is_internal_error() {
    let e = run("pg_describe_object", &[Datum::Oid(1), Datum::Oid(1), Datum::Int4(0)]).unwrap_err();
    assert_eq!(e.message, "unsupported object class: 1");
}

#[test]
fn qualified_name_splitting() {
    assert_eq!(split_qualified_name("t").unwrap(), vec!["t"]);
    assert_eq!(split_qualified_name("Public.T").unwrap(), vec!["public", "t"]);
    assert_eq!(split_qualified_name("\"Mixed\".\"a.b\"").unwrap(), vec!["Mixed", "a.b"]);
    assert_eq!(split_qualified_name("\"q\"\"x\"").unwrap(), vec!["q\"x"]);
    assert!(split_qualified_name("a..b").is_err());
    assert!(split_qualified_name("\"open").is_err());
    assert!(split_qualified_name("").is_err());
}

#[test]
fn comma_splitting() {
    assert_eq!(split_top_level_commas("1, 'a,b', f(2, 3)"), vec!["1", "'a,b'", "f(2, 3)"]);
    assert_eq!(split_top_level_commas("x"), vec!["x"]);
}

#[test]
fn function_shape_detection() {
}

#[test]
fn arg_default_edge_cases() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let p = catalog_data::procs_named("pg_get_userbyid").next().unwrap();
    assert_eq!(function_arg_default(&env, p.oid, 1).expect("printed"), None);
    assert_eq!(function_arg_default(&env, p.oid, 0).expect("printed"), None);
    assert_eq!(function_arg_default(&env, 0xFFFF_FF00, 1).expect("printed"), None);
}

#[test]
fn missing_type_words() {
    assert_eq!(missing_type_word(ObjClass::Relation), "relation");
    assert_eq!(missing_type_word(ObjClass::Namespace), "schema");
}

#[test]
fn object_address_large_object_without_store() -> Result<()> {
    struct DummySession;
    impl crate::session::SessionInfo for DummySession {
        fn settings(&self) -> Result<Vec<crate::session::SettingRow>> { Ok(Vec::new()) }
        fn sequence_state(&self, _: Oid) -> Result<Option<crate::session::SequenceStateRow>> { Ok(None) }
    }
    let (_kv, env) = testing::bootstrapped()?;
    let session = DummySession;
    let io = pgarbor_types::IoConfig::default();
    let ctx = CatalogCallCtx { env: &env, session: &session, io_config: &io };
    let proc = catalog_data::procs_named("pg_get_object_address").next().expect("pg_get_object_address");
    let empty = text_array(Vec::new());
    let err = call(&ctx, proc, &[Datum::text("large object"), text_array(vec!["12345".into()]), empty.clone()])
        .expect_err("large object requires store");
    assert!(err.is_unimplemented());
    assert!(err.message.contains("pg_get_object_address for a large object here"));
    let bad = call(&ctx, proc, &[Datum::text("large object"), text_array(vec!["nope".into()]), empty])
        .expect_err("invalid large object oid");
    assert_eq!(bad.sqlstate.code(), "22P02");
    Ok(())
}

#[test]
fn partkeydef_of_an_older_expression_key_has_one_collate_clause() -> Result<()> {
    use crate::model::relation::PartitionKey;
    use crate::model::StoredExpr;
    use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
    use crate::model::relation::{Persistence, RelKind};
    let (mut kv, env) = testing::bootstrapped()?;
    let mut oid = 0;
    let spec = CreateTableSpec {
        namespace: 2200,
        name: "t".into(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("b", pgarbor_types::TypeId::TEXT)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, mut env) = testing::run(&mut kv, &env, |t| {
        oid = t.create_table(&spec)?.ok_or_else(|| PgError::internal("no table"))?.table;
        Ok(())
    })?;
    let c = 950;
    // As written before `expr_collations`: the expression's collation is in `collations`.
    for sql in ["(lower(b) COLLATE \"C\")", "lower(b)"] {
        let (_, next) = testing::run(&mut kv, &env, |t| {
            t.update_relation(oid, |r| {
                r.partition_key = Some(PartitionKey {
                    strategy: b'r',
                    columns: vec![0],
                    exprs: vec![StoredExpr::new(sql)],
                    expr_types: vec![pgarbor_types::TypeId::TEXT],
                    expr_collations: Vec::new(),
                    collations: vec![c],
                    opclasses: Vec::new(),
                    placed_by_collation: true,
                });
                Ok(())
            })
        })?;
        let expected = if sql.contains("COLLATE") { format!("RANGE (({sql}))") } else { format!("RANGE ({sql})") };
        assert_eq!(partkeydef(&next, oid)?, Some(expected));
        env = next;
    }
    Ok(())
}
