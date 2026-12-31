use super::*;
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use crate::seclabel::LabelProvider;
use crate::testing;
use pgarbor_types::TypeId;

fn test_provider() -> LabelProvider {
    LabelProvider { name: "dummy".into(), check: std::sync::Arc::new(|_, _| Ok(())) }
}

#[test]
fn security_label_on_index_column_is_42809() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let tspec = CreateTableSpec {
        namespace: 2200,
        name: "t_idx".into(),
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
            name: "t_idx_a_idx".into(),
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
    let idx_col = QName { schema: Some("public".into()), name: "t_idx_a_idx".into() };
    let addr = resolve_column_member(&env, &idx_col, "a")?;
    assert_eq!(addr, ObjectAddress::column(idx_oid, 1));
    let err = testing::run(&mut kv, &env, |t| t.security_label(&addr, &test_provider(), Some("lbl"))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(err.message, "cannot set security label on relation \"t_idx_a_idx\"");
    assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));

    // Missing column on an index reports 42703.
    let missing = resolve_column_member(&env, &idx_col, "no_such_col").unwrap_err();
    assert_eq!(missing.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(missing.message, "column \"no_such_col\" of relation \"t_idx_a_idx\" does not exist");

    // System index column also resolves and is rejected with 42809 by security_label.
    let sys_idx = crate::builtin::SYSTEM_RELS
        .iter()
        .find(|r| r.kind == b'i' && !r.columns.is_empty())
        .expect("builtin system index");
    let sys_qname = QName { schema: Some("pg_catalog".into()), name: sys_idx.name.into() };
    let sys_addr = resolve_column_member(&env, &sys_qname, sys_idx.columns[0].name)?;
    assert_eq!(sys_addr, ObjectAddress::column(sys_idx.oid, sys_idx.columns[0].attnum));
    let err = testing::run(&mut kv, &env, |t| t.security_label(&sys_addr, &test_provider(), Some("lbl"))).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(err.message, format!("cannot set security label on relation \"{}\"", sys_idx.name));
    assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));
    Ok(())
}

#[test]
fn resolve_relation_member_covers_pg187_object_type_any_name() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let rel = |oid: Oid, name: &str, kind: RelKind| Relation {
        filenode: 0,
        tablespace: 0,
        detach_pending: false,
        had_subclass: false,
        had_index: false,
        had_trigger: false,
        system_acls: Vec::new(),
        oid,
        name: name.into(),
        namespace: 2200,
        kind,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: Default::default(),
        columns: vec![Column::new(1, "a", TypeId::INT4, 0)],
        rowtype: 0,
        array_type: 0,
        array_type_name: None,
        options: Vec::new(),
        acl: None,
        replica_identity: ReplicaIdentity::Default,
        row_security: false,
        force_row_security: false,
        toast: None,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        view: None,
        partition_key: None,
        partition_of: None,
        of_type: None,
        access_method: 0,
        inherits: Vec::new(),
    };
    let (mut tbl, mut vw, mut mv, mut ft, mut seq, mut ix) = (0, 0, 0, 0, 0, 0);
    let (_, env) = testing::run(&mut kv, &env, |t| {
        tbl = t.new_oid()?;
        t.put(CatalogObject::Relation(rel(tbl, "m_tbl", RelKind::Table)))?;
        vw = t.new_oid()?;
        t.put(CatalogObject::Relation(rel(vw, "m_vw", RelKind::View)))?;
        mv = t.new_oid()?;
        t.put(CatalogObject::Relation(rel(mv, "m_mv", RelKind::MatView)))?;
        ft = t.new_oid()?;
        t.put(CatalogObject::Relation(rel(ft, "m_ft", RelKind::ForeignTable)))?;
        seq = t.new_oid()?;
        t.put(CatalogObject::Sequence(Sequence {
            oid: seq,
            name: "m_seq".into(),
            namespace: 2200,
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
        }))?;
        ix = t.new_oid()?;
        t.put(CatalogObject::Index(Index {
            checked_with: 0,
            filenode: 0,
            tablespace: 0,
            oid: ix,
            name: "m_ix".into(),
            namespace: 2200,
            table: tbl,
            owner: 10,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: Vec::new(),
            n_key_columns: 0,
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
    let q = |n: &str| QName { schema: Some("public".into()), name: n.into() };
    for (kw, name, oid) in [
        ("table", "m_tbl", tbl),
        ("view", "m_vw", vw),
        ("materialized view", "m_mv", mv),
        ("sequence", "m_seq", seq),
        ("index", "m_ix", ix),
        ("foreign table", "m_ft", ft),
    ] {
        assert_eq!(resolve_relation_member(&env, kw, &q(name))?, ObjectAddress::relation(oid));
    }
    let wrong = resolve_relation_member(&env, "view", &q("m_tbl")).unwrap_err();
    assert_eq!(wrong.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(wrong.message, "\"m_tbl\" is not a view");
    let bad = resolve_relation_member(&env, "bogus", &q("m_tbl")).unwrap_err();
    assert_eq!(bad.sqlstate, SqlState::INTERNAL_ERROR);
    Ok(())
}

#[test]
fn resolve_ext_object_handles_language_event_trigger_publication_subscription() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (mut et_oid, mut pub_oid, mut sub_oid) = (0, 0, 0);
    let (_, env) = testing::run(&mut kv, &env, |t| {
        et_oid = t.new_oid()?;
        t.put_ext(ExtObject::EventTrigger(crate::model::ext::EventTrigger {
            oid: et_oid,
            name: "et_lbl".into(),
            owner: 10,
            event: "ddl_command_start".into(),
            func: 0,
            enabled: b'O',
            tags: Vec::new(),
        }))?;
        pub_oid = t.new_oid()?;
        t.put_ext(ExtObject::Publication(crate::model::ext::Publication {
            oid: pub_oid,
            name: "pub_lbl".into(),
            owner: 10,
            all_tables: true,
            insert: true,
            update: true,
            delete: true,
            truncate: true,
            via_partition_root: false,
            generated_stored: false,
        }))?;
        sub_oid = t.new_oid()?;
        t.put_ext(ExtObject::Subscription(crate::model::ext::Subscription {
            oid: sub_oid,
            database: env.database(),
            name: "sub_lbl".into(),
            owner: 10,
            conninfo: "dbname=test".into(),
            publications: vec!["pub_lbl".into()],
            enabled: false,
            slot_name: None,
            binary: false,
            streaming: b'f',
            two_phase: false,
            disable_on_error: false,
            password_required: true,
            run_as_owner: false,
            failover: false,
            origin: "any".into(),
            skip_lsn: 0,
            synchronous_commit: "off".into(),
        }))
    })?;
    let lang_addr = resolve_ext_object(&env, &ExtObjRef::Language("sql".into()), false)?.expect("sql lang");
    assert_eq!(lang_addr.class, ObjClass::Language);
    assert_eq!(resolve_ext_object(&env, &ExtObjRef::EventTrigger("et_lbl".into()), false)?, Some(ObjectAddress::new(ObjClass::EventTrigger, et_oid)));
    assert_eq!(resolve_ext_object(&env, &ExtObjRef::Publication("pub_lbl".into()), false)?, Some(ObjectAddress::new(ObjClass::Publication, pub_oid)));
    assert_eq!(resolve_ext_object(&env, &ExtObjRef::Subscription("sub_lbl".into()), false)?, Some(ObjectAddress::new(ObjClass::Subscription, sub_oid)));
    for missing in [
        ExtObjRef::Language("no_such_lang".into()),
        ExtObjRef::EventTrigger("no_such_et".into()),
        ExtObjRef::Publication("no_such_pub".into()),
        ExtObjRef::Subscription("no_such_sub".into()),
    ] {
        assert_eq!(resolve_ext_object(&env, &missing, true)?, None);
        assert_eq!(resolve_ext_object(&env, &missing, false).unwrap_err().sqlstate, SqlState::UNDEFINED_OBJECT);
    }
    Ok(())
}
