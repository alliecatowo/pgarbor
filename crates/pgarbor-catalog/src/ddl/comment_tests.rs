use super::*;
use pgarbor_common::FIRST_NORMAL_OID;

#[test]
fn column_comment_key_uses_attnum_as_objsubid() {
    let key = CatalogTxn::description_key_for(&ObjectAddress::column(16400, 3)).unwrap();
    assert_eq!(key, DescriptionKey { objoid: 16400, classoid: 1259, objsubid: 3 });
}

#[test]
fn relation_and_whole_object_keys_have_subid_zero() {
    let key = CatalogTxn::description_key_for(&ObjectAddress::relation(16400)).unwrap();
    assert_eq!(key, DescriptionKey { objoid: 16400, classoid: 1259, objsubid: 0 });
    let key = CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::Constraint, 16401)).unwrap();
    assert_eq!(key, DescriptionKey { objoid: 16401, classoid: 2606, objsubid: 0 });
}

#[test]
fn class_oids_match_pg_catalog() {
    let cases = [
        (ObjectAddress::type_(23), 1247),
        (ObjectAddress::proc(16402), 1255),
        (ObjectAddress::namespace(2200), 2615),
        (ObjectAddress::new(ObjClass::Role, 10), 1260),
        (ObjectAddress::new(ObjClass::Database, 5), 1262),
    ];
    for (addr, classoid) in cases {
        let key = CatalogTxn::description_key_for(&addr).unwrap();
        assert_eq!(key.classoid, classoid);
        assert_eq!(key.objoid, addr.oid);
        assert_eq!(key.objsubid, 0);
    }
}

#[test]
fn non_commentable_classes_have_no_key() {
    assert!(CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::AttrDefault, 16403)).is_none());
    assert!(CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::Collation, 100)).is_none());
}

#[test]
fn pinned_addresses_are_below_first_normal_oid() {
    assert!(ObjectAddress::type_(23).oid < FIRST_NORMAL_OID);
    assert!(ObjectAddress::type_(23).is_pinned());
    assert!(!ObjectAddress::relation(FIRST_NORMAL_OID).is_pinned());
}

#[test]
fn comment_on_index_column_is_42809() -> Result<()> {
    use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
    use crate::env::CatalogEnv;
    use crate::search_path::ResolvedSearchPath;
    use crate::testing;
    use pgarbor_types::TypeId;

    let (mut kv, env) = testing::bootstrapped()?;
    let tspec = CreateTableSpec {
        namespace: 2200,
        name: "t_cmt_idx".into(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let mut idx_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let table = t.create_table(&tspec)?.expect("created table").table;
        idx_oid = t.new_oid()?;
        t.put(CatalogObject::Index(Index {
            checked_with: 0,
            filenode: 0,
            tablespace: 0,
            oid: idx_oid,
            name: "t_cmt_idx_a_idx".into(),
            namespace: 2200,
            table,
            owner: 10,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: vec![IndexKey {
                column: Some(1),
                expr: None,
                name: "a".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                opclass: 1978,
                descending: false,
                nulls_first: false,
                stat_target: None,
                opclass_options: Vec::new(),
                entry_collation: 0,
            }],
            n_key_columns: 1,
            unique: false,
            nulls_not_distinct: false,
            primary: false,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: true,
            state: Default::default(),
            replident: false,
            predicate: None,
            constraint: None,
            options: Vec::new(),
            persistence: Persistence::Permanent,
            parent: 0,
            citext_by_ctype: true,
            keys_by_opclass: true,
        }))
    })?;

    // User index column -> 42809 (PG 18.7 `comment.c:93-105`).
    let addr = ObjectAddress::column(idx_oid, 1);
    let err = testing::run(&mut kv, &env, |t| t.comment_on(&addr, Some("x"))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(err.message, "cannot set comment on relation \"t_cmt_idx_a_idx\"");
    assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));

    // Missing column on an index -> 42703.
    let missing = ObjectAddress::column(idx_oid, 99);
    let err = testing::run(&mut kv, &env, |t| t.comment_on(&missing, Some("x"))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);

    // Non-owner hits 42501 before the relkind check (PG 18.7 `comment.c:75-105`).
    let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
    let err = testing::run(&mut kv, &stranger, |t| t.comment_on(&addr, Some("x"))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

    // System index column -> 42809 as superuser.
    let sys_idx = builtin::SYSTEM_RELS
        .iter()
        .find(|r| r.kind == b'i' && !r.columns.is_empty())
        .expect("builtin system index");
    let sys_addr = ObjectAddress::column(sys_idx.oid, sys_idx.columns[0].attnum);
    let err = testing::run(&mut kv, &env, |t| t.comment_on(&sys_addr, Some("x"))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(err.message, format!("cannot set comment on relation \"{}\"", sys_idx.name));
    assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));
    Ok(())
}

#[test]
fn comment_on_sequence_column_is_42809_and_missing_is_42703() -> Result<()> {
    use crate::ddl::spec::{CreateSequenceSpec, SequenceOptions};
    use crate::testing;

    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = 0;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        seq_oid = t
            .create_sequence(&CreateSequenceSpec {
                namespace: 2200,
                name: "s_cmt".into(),
                owner: 10,
                persistence: Persistence::Permanent,
                options: SequenceOptions::default(),
                owned_by: None,
                if_not_exists: false,
            })?
            .expect("created sequence");
        Ok(())
    })?;

    // last_value (1), log_cnt (2), is_called (3) -> 42809 (PG 18.7 `comment.c:93-105`).
    for attnum in 1..=3 {
        let err = testing::run(&mut kv, &env, |t| t.comment_on(&ObjectAddress::column(seq_oid, attnum), Some("x")))
            .unwrap_err();
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, "cannot set comment on relation \"s_cmt\"");
        assert_eq!(err.detail.as_deref(), Some("This operation is not supported for sequences."));
    }
    // Nonexistent column on a sequence -> 42703.
    let err = testing::run(&mut kv, &env, |t| t.comment_on(&ObjectAddress::column(seq_oid, 4), Some("x")))
        .unwrap_err();
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
    Ok(())
}
