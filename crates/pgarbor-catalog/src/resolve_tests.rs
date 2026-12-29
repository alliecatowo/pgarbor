use crate::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateEnumSpec, CreateTableSpec};
use crate::model::{Persistence, RelKind};
use crate::snapshot::ClassRef;
use crate::{builtin, testing};
use pgarbor_common::SqlState;
use pgarbor_types::TypeId;

fn table_spec(ns: u32, name: &str, pk: bool) -> CreateTableSpec {
    CreateTableSpec {
        namespace: ns,
        name: name.to_string(),
        owner: builtin::BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::INT4)],
        constraints: if pk {
            vec![ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
                columns: vec!["a".to_string()],
                include: vec![],
            })]
        } else {
            vec![]
        },
        options: vec![],
        if_not_exists: false,
        inherits: vec![],
        extra: Default::default(),
    }
}

#[test]
fn system_relation_via_implicit_pg_catalog() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let c = env.lookup_class(None, "pg_class").unwrap();
    assert!(matches!(c, Some(ClassRef::Relation(_))));
    assert_eq!(env.lookup_class(Some("nos"), "x").unwrap(), None);
    let e = env.resolve_class(None, "nosuch").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::UNDEFINED_TABLE);
    assert_eq!(e.message, "relation \"nosuch\" does not exist");
}

#[test]
fn creation_namespace_rules() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let e = env.creation_namespace_for(Some("pg_catalog"), "t").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    assert_eq!(e.message, "permission denied to create \"pg_catalog.t\"");
    let e = env.creation_namespace_for(Some("nos"), "t").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_SCHEMA_NAME);
    assert_eq!(e.message, "schema \"nos\" does not exist");
    assert_eq!(env.creation_namespace_for(None, "t").unwrap(), builtin::PUBLIC_NAMESPACE);
    assert_eq!(
        env.creation_namespace_for(Some("information_schema"), "t").unwrap(),
        builtin::INFORMATION_SCHEMA_NAMESPACE
    );
}

#[test]
fn user_row_types_resolve_in_information_schema() {
    let (mut kv, env) = testing::bootstrapped().unwrap();
    let ns = builtin::INFORMATION_SCHEMA_NAMESPACE;
    let (_r, env) =
        testing::run(&mut kv, &env, |t| t.create_table(&table_spec(ns, "hidden2", false)).map(|_| ())).unwrap();
    assert!(env.lookup_type(Some("information_schema"), "hidden2").unwrap().is_some());
}

#[test]
fn builtin_types_and_functions() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(env.lookup_type(None, "int4").unwrap(), Some(23));
    assert_eq!(env.lookup_type(Some("pg_catalog"), "_int4").unwrap(), Some(1007));
    assert_eq!(env.lookup_type(None, "nosuchtype").unwrap(), None);
    assert!(env.type_is_visible(23).unwrap());
    assert!(!env.type_is_visible(999_999).unwrap());
    let cands = env.function_candidates(None, "abs").unwrap();
    assert!(cands.len() >= 2);
    assert!(cands.iter().all(|c| c.path_pos == 0 && c.name == "abs"));
    assert!(env.function_candidates(None, "no_such_fn_xyz").unwrap().is_empty());
    let e = env.function_candidates(Some("nos"), "abs").unwrap_err();
    assert_eq!(e.message, "schema \"nos\" does not exist");
    assert!(env.function_is_visible(cands[0].oid).unwrap());
}

#[test]
fn roles_and_collations() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert_eq!(env.role_oid("postgres").unwrap(), 10);
    assert_eq!(env.role_oid("nosuch").unwrap_err().message, "role \"nosuch\" does not exist");
    assert_eq!(env.collation_oid(None, "default").unwrap(), 100);
    assert_eq!(env.collation_oid(None, "C").unwrap(), 950);
    assert_eq!(env.collation_oid(Some("pg_catalog"), "POSIX").unwrap(), 951);
    let e = env.collation_oid(None, "nosuch").unwrap_err();
    assert_eq!(e.message, "collation \"nosuch\" for encoding \"UTF8\" does not exist");
}

#[test]
fn display_names_and_qualifier() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let oid = env.lookup_class(None, "pg_class").unwrap().map(|c| c.oid()).unwrap_or(0);
    assert_ne!(oid, 0);
    assert!(env.relation_is_visible(oid).unwrap());
    assert_eq!(env.qualified_class_name(oid).unwrap(), "pg_class");
    assert!(!env.relation_is_visible(4_000_000_000).unwrap());
    let e = env.qualified_class_name(4_000_000_000).unwrap_err();
    assert_eq!(e.message, "cache lookup failed for relation 4000000000");
    assert_eq!(env.schema_qualifier(builtin::PUBLIC_NAMESPACE, "t", true).unwrap(), None);
    assert_eq!(
        env.schema_qualifier(builtin::PG_TOAST_NAMESPACE, "t", true).unwrap(),
        Some("pg_toast".to_string())
    );
}

#[test]
fn user_objects_resolution_and_shadowing() {
    let (mut kv, env) = testing::bootstrapped().unwrap();
    let public = builtin::PUBLIC_NAMESPACE;
    let (_r, env) =
        testing::run(&mut kv, &env, |t| t.create_table(&table_spec(public, "t", true)).map(|_| ())).unwrap();
    let (_r, env) = testing::run(&mut kv, &env, |t| {
        t.create_enum(&CreateEnumSpec {
            namespace: public,
            name: "mood".into(),
            owner: builtin::BOOTSTRAP_SUPERUSER,
            labels: vec!["sad".into(), "ok".into()],
        })
        .map(|_| ())
    })
    .unwrap();

    let rel = env.resolve_relation(None, "t").unwrap();
    assert_eq!(rel.name, "t");
    let e = env.resolve_relation(None, "t_pkey").unwrap_err();
    assert_eq!(e.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(e.message, "cannot open relation \"t_pkey\"");
    assert_eq!(e.detail.as_deref(), Some("This operation is not supported for indexes."));

    let mood = env.lookup_type(None, "mood").unwrap().unwrap();
    let arr = env.lookup_type(None, "_mood").unwrap().unwrap();
    assert_ne!(mood, arr);
    assert!(env.type_is_visible(mood).unwrap());
    assert!(env.type_is_visible(arr).unwrap());

    // A same-named table in public is hidden by pg_catalog's earlier entry.
    let (_r, env) =
        testing::run(&mut kv, &env, |t| t.create_table(&table_spec(public, "pg_class", false)).map(|_| ()))
            .unwrap();
    let shadow = env.lookup_class(Some("public"), "pg_class").unwrap().unwrap().oid();
    let sys = env.lookup_class(Some("pg_catalog"), "pg_class").unwrap().unwrap().oid();
    assert!(!env.relation_is_visible(shadow).unwrap());
    assert!(env.relation_is_visible(sys).unwrap());
    assert_eq!(env.qualified_class_name(shadow).unwrap(), "public.pg_class");
    assert_eq!(env.lookup_class(None, "pg_class").unwrap().unwrap().oid(), sys);
}
