use super::*;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
use crate::testing;
use pgarbor_common::MemKv;

fn create(kv: &mut MemKv, env: &CatalogEnv, name: &str, cols: Vec<ColumnSpec>) -> Result<(Oid, CatalogEnv)> {
    let spec = CreateTableSpec {
        namespace: PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: cols,
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let mut oid = 0;
    let (_, env) = testing::run(kv, env, |t| {
        oid = t.create_table(&spec)?.map(|c| c.table).unwrap_or(0);
        Ok(())
    })?;
    Ok((oid, env))
}

#[test]
fn sequence_bounds_follow_type() {
    let seq = Sequence {
        oid: 1,
        name: "s".into(),
        namespace: PUBLIC_NAMESPACE,
        owner: BOOTSTRAP_SUPERUSER,
        persistence: Persistence::Permanent,
        type_oid: 23,
        start: 1,
        increment: 1,
        min: 1,
        max: i32::MAX as i64,
        cache: 1,
        cycle: false,
        owned_by: None,
        identity: true,
        acl: None,
        column_acls: Default::default(),
    };
    assert_eq!(retarget_sequence_bounds(&seq, 20).unwrap(), (1, i64::MAX));
    let mut custom = seq.clone();
    custom.max = 100_000;
    let e = retarget_sequence_bounds(&custom, 21).unwrap_err();
    assert_eq!(e.sqlstate.code(), "22023");
    assert_eq!(e.message, "MAXVALUE (100000) is out of range for sequence data type smallint");
    assert!(retarget_sequence_bounds(&seq, 25).is_err());
}

#[test]
fn plural_words() {
    assert_eq!(kind_plural(RelKind::View), "views");
    assert_eq!(kind_plural(RelKind::MatView), "materialized views");
    assert!(!structure_alterable(RelKind::View));
    assert!(structure_alterable(RelKind::CompositeType));
}

#[test]
fn add_column_fast_default_and_volatile() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = create(&mut kv, &env, "t", vec![ColumnSpec::new("a", TypeId::INT4)])?;

    let mut c = ColumnSpec::new("b", TypeId::INT4);
    c.default = Some(StoredExpr::new("5"));
    c.fast_default = Some("5".into());
    let (res, env) = testing::run(&mut kv, &env, |x| {
        assert_eq!(x.add_column(t, &c, false)?, Some(2));
        Ok(())
    })?;
    assert!(res.outcome.follow_ups.iter().all(|f| !matches!(f, FollowUp::RewriteTable { .. })));
    let col = res.snapshot.relation(t).unwrap().column(2).unwrap().clone();
    assert_eq!(col.missing_value.as_deref(), Some("5"));

    let mut v = ColumnSpec::new("c", TypeId::FLOAT8);
    v.default = Some(StoredExpr::new("random()"));
    v.default_is_volatile = true;
    let (res, env) = testing::run(&mut kv, &env, |x| x.add_column(t, &v, false).map(|_| ()))?;
    assert!(res.outcome.follow_ups.contains(&FollowUp::RewriteTable { table: t }));

    // Duplicate name.
    let dup = ColumnSpec::new("a", TypeId::INT4);
    let err = testing::run(&mut kv, &env, |x| x.add_column(t, &dup, false).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42701");
    assert_eq!(err.message, "column \"a\" of relation \"t\" already exists");
    let (res, _) = testing::run(&mut kv, &env, |x| {
        assert_eq!(x.add_column(t, &dup, true)?, None);
        Ok(())
    })?;
    assert_eq!(res.outcome.notices.len(), 1);
    Ok(())
}

#[test]
fn drop_and_rename_column() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = create(
        &mut kv,
        &env,
        "t",
        vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
    )?;
    let (res, env) = testing::run(&mut kv, &env, |x| x.rename_column(t, "b", "bb", &NoRewrite))?;
    assert_eq!(res.snapshot.relation(t).unwrap().column(2).unwrap().name, "bb");

    let err = testing::run(&mut kv, &env, |x| x.rename_column(t, "ctid", "z", &NoRewrite)).unwrap_err();
    assert_eq!(err.message, "cannot rename system column \"ctid\"");
    let err = testing::run(&mut kv, &env, |x| x.rename_column(t, "nope", "z", &NoRewrite)).unwrap_err();
    assert_eq!(err.message, "column \"nope\" does not exist");
    let err = testing::run(&mut kv, &env, |x| x.rename_column(t, "a", "bb", &NoRewrite)).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42701");

    let (res, env) = testing::run(&mut kv, &env, |x| {
        assert!(x.drop_column(t, "a", DropBehavior::Restrict, false)?);
        Ok(())
    })?;
    let c = res.snapshot.relation(t).unwrap().column(1).unwrap().clone();
    assert!(c.dropped);
    assert_eq!(c.name, Column::dropped_name(1));
    assert_eq!(c.type_id.oid, 0);
    let (res, _) = testing::run(&mut kv, &env, |x| {
        assert!(!x.drop_column(t, "a", DropBehavior::Restrict, true)?);
        Ok(())
    })?;
    assert_eq!(res.outcome.notices.len(), 1);
    Ok(())
}

#[test]
fn alter_type_int4_to_int8() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (t, env) = create(&mut kv, &env, "t", vec![ColumnSpec::new("a", TypeId::INT4)])?;
    let spec = || AlterColumnTypeSpec {
        new_type: TypeId::INT8,
        new_collation: None,
        new_ndims: 0,
        new_default: None,
        needs_rewrite: true,
    };
    let (res, env) = testing::run(&mut kv, &env, |x| x.alter_column_type(t, "a", spec()))?;
    assert_eq!(res.snapshot.relation(t).unwrap().column(1).unwrap().type_id, TypeId::INT8);
    assert!(res.outcome.follow_ups.contains(&FollowUp::RewriteTable { table: t }));
    let err = testing::run(&mut kv, &env, |x| x.alter_column_type(t, "xmin", spec()))
        .unwrap_err();
    assert_eq!(err.message, "cannot alter system column \"xmin\"");
    Ok(())
}
