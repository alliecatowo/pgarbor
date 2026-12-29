use super::*;
use crate::model::{acl_mode, Persistence, Sequence};

fn roles(name: &str) -> Option<Oid> {
    match name {
        "postgres" => Some(10),
        "g" => Some(20),
        "quoted name" => Some(21),
        _ => None,
    }
}

fn seq(oid: Oid, name: &str, ns: Oid) -> Sequence {
    Sequence {
        oid,
        name: name.to_string(),
        namespace: ns,
        owner: 10,
        persistence: Persistence::Permanent,
        type_oid: 20,
        start: 1,
        increment: 1,
        min: 1,
        max: i64::MAX,
        cache: 1,
        cycle: false,
        owned_by: None,
        identity: false,
        acl: None,
        column_acls: Default::default(),
    }
}

fn public_ns() -> Namespace {
    Namespace { oid: 2200, name: "public".into(), owner: 6171, acl: None }
}

#[test]
fn acl_basic() {
    let a = parse_acl_text(Some("{postgres=UC/postgres,=U/postgres}"), &roles).unwrap().unwrap();
    assert_eq!(a.len(), 2);
    assert_eq!(a[0].grantee, 10);
    assert_eq!(a[0].privileges, acl_mode::USAGE | acl_mode::CREATE);
    assert_eq!(a[1].grantee, 0);
    assert_eq!(a[1].grantor, 10);
}

#[test]
fn acl_grant_option_quoted_and_empty() {
    let a = parse_acl_text(Some("{g=r*w/postgres,\"quoted name\"=U/g}"), &roles).unwrap().unwrap();
    assert_eq!(a[0].privileges, acl_mode::SELECT | acl_mode::UPDATE);
    assert_eq!(a[0].grant_options, acl_mode::SELECT);
    assert_eq!(a[1].grantee, 21);
    assert_eq!(a[1].grantor, 20);
    let b = parse_acl_text(Some("{\"\\\"quoted name\\\"=U/g\"}"), &roles).unwrap().unwrap();
    assert_eq!(b[0].grantee, 21);
    assert_eq!(parse_acl_text(Some("{}"), &roles).unwrap(), Some(Vec::new()));
    assert_eq!(parse_acl_text(None, &roles).unwrap(), None);
    assert_eq!(parse_acl_text(Some(""), &roles).unwrap(), None);
}

#[test]
fn acl_unknown_role() {
    let e = parse_acl_text(Some("{nobody=r/postgres}"), &roles).unwrap_err();
    assert_eq!(e.message, "unknown role \"nobody\" in builtin acl");
}

#[test]
fn bootstrap_superuser_is_known_without_its_data_row() {
    // A database other than "postgres" holds no row for the bootstrap superuser: its builtin default still answers.
    let s = CatalogSnapshot::build(CatalogVersion::ZERO, CatalogData::default()).unwrap();
    let role = s.role_by_name("postgres").expect("bootstrap superuser");
    assert_eq!((role.oid, role.superuser), (10, true));
}

#[test]
fn builtin_only_lookups() {
    let s = CatalogSnapshot::builtin_only().unwrap();
    assert_eq!(s.namespace_by_name("pg_catalog").map(|n| n.oid), Some(11));
    assert_eq!(s.namespace_by_name("information_schema").map(|n| n.oid), Some(13293));
    assert_eq!(s.namespace_by_name("pg_toast").map(|n| n.oid), Some(99));
    assert!(s.namespace_by_name("public").is_none());
    assert_eq!(s.class_in_namespace(11, "pg_class"), Some(ClassRef::Relation(1259)));
    assert!(matches!(s.class_in_namespace(11, "pg_class_oid_index"), Some(ClassRef::SystemIndex(_))));
    // Every cluster has its bootstrap superuser, whether or not the data holds its row.
    assert_eq!(s.role_by_name("postgres").map(|r| r.oid), Some(10));
    assert!(s.role_by_name("pg_monitor").is_some());
    assert!(s.database_by_name("template1").is_some());
    assert!(s.database_by_name("postgres").is_none());
}

#[test]
fn duplicate_relation_is_corruption() {
    let mut data = CatalogData::default();
    data.namespaces.insert(2200, public_ns());
    data.sequences.insert(16384, seq(16384, "s", 2200));
    data.sequences.insert(16385, seq(16385, "s", 2200));
    let e = CatalogSnapshot::build(CatalogVersion::ZERO, data).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::DATA_CORRUPTED);
    assert_eq!(e.message, "duplicate catalog entry for relation \"2200.s\"");
}

#[test]
fn missing_namespace_is_corruption() {
    let mut data = CatalogData::default();
    data.sequences.insert(16384, seq(16384, "s", 2200));
    let e = CatalogSnapshot::build(CatalogVersion::ZERO, data).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::DATA_CORRUPTED);
    assert_eq!(e.message, "catalog is corrupt: sequence 16384 references missing namespace 2200");
}

#[test]
fn owned_sequences_indexed_and_sorted() {
    let mut data = CatalogData::default();
    data.namespaces.insert(2200, public_ns());
    let mut s2 = seq(16390, "b", 2200);
    s2.owned_by = Some((16384, 1));
    let mut s1 = seq(16385, "a", 2200);
    s1.owned_by = Some((16384, 1));
    data.sequences.insert(16390, s2);
    data.sequences.insert(16385, s1);
    let s = CatalogSnapshot::build(CatalogVersion::ZERO, data).unwrap();
    assert_eq!(s.indexes().sequences_by_owner[&(16384, 1)], vec![16385, 16390]);
    assert_eq!(s.class_in_namespace(2200, "a"), Some(ClassRef::Sequence(16385)));
    assert!(s.namespace_by_name("public").is_some());
}

fn domain(oid: Oid, base: Oid) -> crate::model::TypeObj {
    crate::model::TypeObj {
        oid, name: format!("d{oid}"), namespace: 11, owner: 10,
        array_type: oid + 1, array_type_name: None, acl: None,
        def: TypeDef::Domain { base: pgarbor_types::TypeId::new(base, -1), not_null: false,
            default: None, collation: 0, ndims: 0 },
    }
}

fn check_graph_both_paths(types: Vec<crate::model::TypeObj>, valid: bool) {
    let mut data = CatalogData::default();
    let mut kv = pgarbor_common::MemKv::default();
    for ty in types {
        crate::persist::put_object(&mut kv, &crate::model::CatalogObject::Type(ty.clone())).expect("encoded row");
        data.types.insert(ty.oid, ty);
    }
    for result in [CatalogSnapshot::build(CatalogVersion::ZERO, data), CatalogSnapshot::load(&kv)] {
        if valid {
            let snap = result.expect("valid domain chain");
            let env = crate::CatalogEnv::with_default_path(snap);
            env.user_type_info(16384).expect("type metadata").expect("domain type");
        } else {
            assert_eq!(result.expect_err("invalid domain graph").sqlstate.code(), "XX001");
        }
    }
}

#[test]
fn domain_graph_rejects_cycles_and_missing_bases() {
    check_graph_both_paths(vec![domain(16384, 16384)], false);
    check_graph_both_paths(vec![domain(16384, 16386), domain(16386, 16384)], false);
    check_graph_both_paths(vec![domain(16384, 999999)], false);
    // Resolving a domain's array metadata also resolves its element domain.
    check_graph_both_paths(vec![domain(16384, 16385)], false);
    check_graph_both_paths(vec![domain(16384, 16387), domain(16386, 16385)], false);
}

#[test]
fn domain_graph_accepts_valid_chains_and_bounds_depth() {
    check_graph_both_paths(vec![domain(16384, 23)], true);
    check_graph_both_paths(vec![domain(16384, 16386), domain(16386, 23)], true);
    let chain = |len: usize| (0..len).map(|i| {
        domain(16384 + 2 * i as u32, if i + 1 == len { 23 } else { 16386 + 2 * i as u32 })
    }).collect();
    // The implicit array introduces one additional metadata-resolution edge.
    check_graph_both_paths(chain(MAX_TYPE_RESOLUTION_DEPTH - 1), true);
    check_graph_both_paths(chain(MAX_TYPE_RESOLUTION_DEPTH + 1), false);
}

/// PostgreSQL keeps `spcacl` in pg_tablespace: a GRANT on the built-in pg_default made before its row was
/// persisted must still show, and a persisted row wins over the legacy object ACL.
#[test]
fn built_in_tablespace_keeps_its_legacy_acl() {
    use crate::acl::{acldefault, AclObject};
    use crate::model::BuiltinObjectAcl;
    let legacy = acldefault(AclObject::Tablespace, 10).unwrap();
    let mut data = CatalogData::default();
    let object = ExtObject::BuiltinObjectAcl(BuiltinObjectAcl { class: ObjClass::Tablespace, oid: 1663, acl: legacy.clone() });
    data.ext.insert(1663, object);
    let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data.clone()).unwrap();
    assert_eq!(snap.tablespace(1663).unwrap().acl.as_ref(), Some(&legacy));
    assert_eq!(snap.tablespace(1664).unwrap().acl, None);
    let mut persisted = snap.tablespace(1663).unwrap().clone();
    persisted.acl = None;
    data.tablespaces.insert(1663, persisted);
    let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data).unwrap();
    assert_eq!(snap.tablespace(1663).unwrap().acl, None);
}
