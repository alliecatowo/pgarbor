use super::*;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use crate::testing;
use pgarbor_common::MemKv;
use pgarbor_types::oids;
use pgarbor_types::TypeId;

/// Bootstrapped catalog plus one `public.<name>(a int4)` table.
fn with_table(name: &str) -> Result<(MemKv, CatalogEnv)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateTableSpec {
        namespace: PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::of(oids::INT4))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    Ok((kv, env))
}

#[test]
fn duplicate_targets_collapse() -> Result<()> {
    let (mut kv, env) = with_table("t")?;
    let targets = [DropTarget::simple("t"), DropTarget::simple("t")];
    let (res, _) = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &targets, false, DropBehavior::Restrict)
    })?;
    assert!(res.snapshot.class_in_namespace(PUBLIC_NAMESPACE, "t").is_none());
    Ok(())
}

#[test]
fn missing_table_is_42p01() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[DropTarget::simple("nosuch")], false, DropBehavior::Restrict)
    })
    .err()
    .expect("missing table must fail");
    assert_eq!(err.sqlstate.code(), "42P01");
    assert_eq!(err.message, "table \"nosuch\" does not exist");
    Ok(())
}

#[test]
fn missing_schema_if_exists_is_notice() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let target = DropTarget { schema: Some("zz_nos".to_string()), name: "a".to_string(), special_role: false, args: None, all_args_lookup: false, arg_spellings: None };
    let (res, _) = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[target], true, DropBehavior::Restrict)
    })?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(res.outcome.notices[0].message, "schema \"zz_nos\" does not exist, skipping");
    Ok(())
}

#[test]
fn missing_schema_without_if_exists_is_3f000() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let target = DropTarget { schema: Some("zz_nos".to_string()), name: "a".to_string(), special_role: false, args: None, all_args_lookup: false, arg_spellings: None };
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[target], false, DropBehavior::Restrict)
    })
    .err()
    .expect("missing schema must fail");
    assert_eq!(err.sqlstate.code(), "3F000");
    assert_eq!(err.message, "schema \"zz_nos\" does not exist");
    Ok(())
}

#[test]
fn qualified_missing_relations_distinguish_schema_and_object_with_if_exists() -> Result<()> {
    let kinds = [DropKind::Table, DropKind::View, DropKind::Index, DropKind::Sequence,
        DropKind::MaterializedView, DropKind::ForeignTable];
    for kind in kinds {
        let (mut kv, env) = testing::bootstrapped()?;
        let missing_schema = DropTarget { schema: Some("zz_nos".into()), name: "absent".into(), special_role: false, args: None, all_args_lookup: false, arg_spellings: None };
        let err = testing::run(&mut kv, &env, |t| t.drop_by_names(kind, &[missing_schema.clone()], false, DropBehavior::Restrict))
            .err().expect("missing schema must fail");
        assert_eq!(err.sqlstate.code(), "3F000");
        assert_eq!(err.message, "schema \"zz_nos\" does not exist");

        let (res, _) = testing::run(&mut kv, &env, |t| t.drop_by_names(kind, &[missing_schema], true, DropBehavior::Restrict))?;
        assert_eq!(res.outcome.notices[0].message, "schema \"zz_nos\" does not exist, skipping");

        let missing_object = DropTarget { schema: Some("public".into()), name: "absent".into(), special_role: false, args: None, all_args_lookup: false, arg_spellings: None };
        let err = testing::run(&mut kv, &env, |t| t.drop_by_names(kind, &[missing_object.clone()], false, DropBehavior::Restrict))
            .err().expect("missing relation must fail");
        assert_eq!(err.sqlstate.code(), if kind == DropKind::Index { "42704" } else { "42P01" });
        assert_eq!(err.message, format!("{} \"absent\" does not exist", relation_word(kind)));
        let (res, _) = testing::run(&mut kv, &env, |t| t.drop_by_names(kind, &[missing_object], true, DropBehavior::Restrict))?;
        assert_eq!(res.outcome.notices.len(), 1);
        assert_eq!(res.outcome.notices[0].message, format!("{} \"absent\" does not exist, skipping", relation_word(kind)));
    }
    Ok(())
}

#[test]
fn qualified_drop_then_repeat_uses_fresh_snapshot_and_bare_name() -> Result<()> {
    let (mut kv, env) = with_table("t")?;
    // A qualifier must still constrain lookup, even though diagnostics omit it.
    let elsewhere = DropTarget {
        schema: Some("pg_catalog".into()), ..DropTarget::simple("t")
    };
    let (res, env) = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[elsewhere], true, DropBehavior::Restrict)
    })?;
    assert!(res.snapshot.class_in_namespace(PUBLIC_NAMESPACE, "t").is_some());
    assert_eq!(res.outcome.notices[0].message, "table \"t\" does not exist, skipping");
    let target = DropTarget {
        schema: Some("public".into()), ..DropTarget::simple("t")
    };
    let (res, env) = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[target.clone()], false, DropBehavior::Restrict)
    })?;
    assert!(res.snapshot.class_in_namespace(PUBLIC_NAMESPACE, "t").is_none());
    assert!(res.outcome.notices.is_empty());
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[target.clone()], false, DropBehavior::Restrict)
    }).err().expect("repeated drop must fail");
    assert_eq!(err.sqlstate.code(), "42P01");
    assert_eq!(err.message, "table \"t\" does not exist");
    let (res, _) = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[target], true, DropBehavior::Restrict)
    })?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(res.outcome.notices[0].message, "table \"t\" does not exist, skipping");
    Ok(())
}

#[test]
fn missing_index_and_type_are_42704() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Index, &[DropTarget::simple("nosuch")], false, DropBehavior::Restrict)
    })
    .err()
    .expect("missing index must fail");
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "index \"nosuch\" does not exist");
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Type, &[DropTarget::simple("nosuch")], false, DropBehavior::Restrict)
    })
    .err()
    .expect("missing type must fail");
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "type \"nosuch\" does not exist");
    Ok(())
}

#[test]
fn routine_with_args_if_exists_notice_uses_internal_names() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let target = DropTarget { schema: None, name: "nosuch".to_string(), special_role: false, args: Some(vec![oids::INT4]), all_args_lookup: false, arg_spellings: None };
    let (res, _) = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Function, &[target], true, DropBehavior::Restrict)
    })?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(res.outcome.notices[0].message, "function nosuch(pg_catalog.int4) does not exist, skipping");
    Ok(())
}

#[test]
fn routine_without_args_missing_is_42883() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Function, &[DropTarget::simple("nosuch")], false, DropBehavior::Restrict)
    })
    .err()
    .expect("missing function must fail");
    assert_eq!(err.sqlstate.code(), "42883");
    assert_eq!(err.message, "could not find a function named \"nosuch\"");
    Ok(())
}

#[test]
fn system_relation_is_permission_denied() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let target = DropTarget { schema: Some("pg_catalog".to_string()), name: "pg_class".to_string(), special_role: false, args: None, all_args_lookup: false, arg_spellings: None };
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_by_names(DropKind::Table, &[target], false, DropBehavior::Restrict)
    })
    .err()
    .expect("system relation must not drop");
    assert_eq!(err.sqlstate.code(), "42501");
    assert_eq!(err.message, "permission denied: \"pg_class\" is a system catalog");
    Ok(())
}
