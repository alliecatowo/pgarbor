use super::*;
use crate::testing;
use pgarbor_types::TypeId;

const PUBLIC: Oid = crate::builtin::PUBLIC_NAMESPACE;

fn table_spec(name: &str, cols: &[(&str, TypeId)]) -> CreateTableSpec {
    CreateTableSpec {
        namespace: PUBLIC,
        name: name.to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: cols.iter().map(|(n, t)| ColumnSpec::new(*n, *t)).collect(),
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

fn rel_oid(env: &crate::env::CatalogEnv, name: &str) -> Oid {
    env.snapshot().class_in_namespace(PUBLIC, name).map(|c| c.oid()).unwrap_or(0)
}

fn pk(cols: &[&str]) -> ConstraintSpec {
    ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
        columns: cols.iter().map(|s| s.to_string()).collect(),
        include: Vec::new(),
    })
}

fn unique(cols: &[&str]) -> ConstraintSpec {
    ConstraintSpec::new(ConstraintSpecKind::Unique {
        columns: cols.iter().map(|s| s.to_string()).collect(),
        include: Vec::new(),
        nulls_not_distinct: false,
    })
}

fn fk(cols: &[&str], ref_table: Oid, ref_cols: &[&str]) -> ConstraintSpec {
    ConstraintSpec::new(ConstraintSpecKind::ForeignKey {
        columns: cols.iter().map(|s| s.to_string()).collect(),
        ref_table,
        ref_columns: ref_cols.iter().map(|s| s.to_string()).collect(),
        on_update: FkAction::NoAction,
        on_delete: FkAction::NoAction,
        match_type: FkMatch::Simple,
        delete_set_columns: Vec::new(),
    })
}

/// Bootstrapped catalog with `t(id int, a int, x text)`.
fn setup() -> Result<(pgarbor_common::MemKv, crate::env::CatalogEnv)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = table_spec("t", &[("id", TypeId::INT4), ("a", TypeId::INT4), ("x", TypeId::TEXT)]);
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    Ok((kv, env))
}

#[test]
fn pk_creates_not_null_index_and_follow_ups() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let mut created = Vec::new();
    let (res, env) = testing::run(&mut kv, &env, |tx| {
        created = tx.add_constraint(t, &pk(&["id"]))?;
        Ok(())
    })?;
    assert_eq!(created.len(), 2);
    let snap = env.snapshot();
    let names: Vec<&str> = snap.constraints_of(t).iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"t_id_not_null"));
    assert!(names.contains(&"t_pkey"));
    assert_eq!(snap.relation(t).and_then(|r| r.column_by_name("id")).map(|c| c.not_null), Some(true));
    let pkc = snap.primary_key(t).expect("pk");
    let idx = snap.index(pkc.index).expect("index");
    assert!(idx.primary && idx.unique);
    assert_eq!(idx.name, "t_pkey");
    assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::ValidateNotNull { attnum: 1, .. })));
    assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::BuildIndex { .. })));
    Ok(())
}

#[test]
fn second_primary_key_rejected() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
    let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["a"])).map(|_| ())).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::INVALID_TABLE_DEFINITION);
    assert_eq!(err.message, "multiple primary keys for table \"t\" are not allowed");
    Ok(())
}

#[test]
fn fk_requires_matching_unique_key() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let spec2 = table_spec("t2", &[("x", TypeId::INT4)]);
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec2).map(|_| ()))?;
    let t2 = rel_oid(&env, "t2");
    let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(t2, &fk(&["x"], t, &["a"])).map(|_| ())).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::INVALID_FOREIGN_KEY);
    assert_eq!(err.message, "there is no unique constraint matching given keys for referenced table \"t\"");
    // Without columns and without a primary key.
    let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(t2, &fk(&["x"], t, &[])).map(|_| ())).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
    assert_eq!(err.message, "there is no primary key for referenced table \"t\"");
    Ok(())
}

#[test]
fn fk_incompatible_types_and_success() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
    let spec2 = table_spec("f", &[("x", TypeId::TEXT), ("y", TypeId::INT8)]);
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec2).map(|_| ()))?;
    let f = rel_oid(&env, "f");
    let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(f, &fk(&["x"], t, &["id"])).map(|_| ())).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
    assert_eq!(err.message, "foreign key constraint \"f_x_fkey\" cannot be implemented");
    assert_eq!(
        err.detail.as_deref(),
        Some("Key columns \"x\" of the referencing table and \"id\" of the referenced table are of incompatible types: text and integer.")
    );
    // bigint -> integer is fine (cross-type operator), referencing the primary key implicitly.
    let mut made = Vec::new();
    let (res, env) = testing::run(&mut kv, &env, |tx| {
        made = tx.add_constraint(f, &fk(&["y"], t, &[]))?;
        Ok(())
    })?;
    assert_eq!(made.len(), 1);
    let c = env.snapshot().constraint(made[0]).expect("fk").clone();
    assert_eq!(c.name, "f_y_fkey");
    assert_eq!(c.fk.as_ref().map(|k| k.ref_columns.clone()), Some(vec![1]));
    assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::ValidateForeignKey { .. })));
    Ok(())
}

#[test]
fn drop_pk_with_inbound_fk_restricted_and_not_null_stays() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
    let spec2 = table_spec("t2", &[("x", TypeId::INT4)]);
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec2).map(|_| ()))?;
    let t2 = rel_oid(&env, "t2");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t2, &fk(&["x"], t, &["id"])).map(|_| ()))?;
    let err = testing::run(&mut kv, &env, |tx| {
        tx.drop_constraint(t, "t_pkey", DropBehavior::Restrict, false).map(|_| ())
    })
    .err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
    assert_eq!(err.message, "cannot drop constraint t_pkey on table t because other objects depend on it");
    assert_eq!(err.detail.as_deref(), Some("constraint t2_x_fkey on table t2 depends on index t_pkey"));
    // CASCADE drops the FK too; the NOT NULL constraint and attnotnull remain.
    let (_, env) = testing::run(&mut kv, &env, |tx| {
        tx.drop_constraint(t, "t_pkey", DropBehavior::Cascade, false).map(|_| ())
    })?;
    let snap = env.snapshot();
    assert!(snap.constraints_of(t).iter().any(|c| c.name == "t_id_not_null"));
    assert!(snap.primary_key(t).is_none());
    assert_eq!(snap.relation(t).and_then(|r| r.column_by_name("id")).map(|c| c.not_null), Some(true));
    Ok(())
}

#[test]
fn drop_missing_constraint() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let err = testing::run(&mut kv, &env, |tx| tx.drop_constraint(t, "nope", DropBehavior::Restrict, false).map(|_| ()))
        .err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
    assert_eq!(err.message, "constraint \"nope\" of relation \"t\" does not exist");
    let mut dropped = true;
    let (res, _) = testing::run(&mut kv, &env, |tx| {
        dropped = tx.drop_constraint(t, "nope", DropBehavior::Restrict, true)?;
        Ok(())
    })?;
    assert!(!dropped);
    assert_eq!(res.outcome.notices.len(), 1);
    Ok(())
}

#[test]
fn rename_pk_renames_index() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.rename_constraint(t, "t_pkey", "t_pk"))?;
    let snap = env.snapshot();
    let c = snap.primary_key(t).expect("pk");
    assert_eq!(c.name, "t_pk");
    assert_eq!(snap.index(c.index).map(|i| i.name.as_str()), Some("t_pk"));
    let err = testing::run(&mut kv, &env, |tx| tx.rename_constraint(t, "nope", "z")).err();
    let err = err.expect("must fail");
    assert_eq!(err.message, "constraint \"nope\" for table \"t\" does not exist");
    Ok(())
}

#[test]
fn unnamed_checks_use_distinct_referenced_columns_and_avoid_collisions() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut spec = table_spec("c", &[("x", TypeId::INT4), ("z", TypeId::INT4)]);
    let check = |sql: &str, columns: &[&str]| {
        ConstraintSpec::new(ConstraintSpecKind::Check {
            expr: StoredExpr::new(sql),
            columns: columns.iter().map(|name| name.to_string()).collect(),
            no_inherit: false,
        })
    };
    let multi = check("((x + z) = 0)", &["x", "z"]);
    // PG counts `tableoid` as a second Var, so this one is named after the table alone.
    let mut with_system = check("((x > 0) AND (tableoid <> 0))", &["x"]);
    with_system.check_system_vars = true;
    spec.constraints = vec![
        multi.clone(),
        check("NULL::boolean", &[]),
        check("((x + x) >= 0)", &["x", "x"]),
        with_system,
    ];
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec).map(|_| ()))?;
    let table = rel_oid(&env, "c");
    let constraints = env.snapshot().constraints_of(table);
    for (name, columns) in [
        ("c_check", &[1, 2][..]),
        ("c_check1", &[][..]),
        ("c_x_check", &[1][..]),
        ("c_check2", &[1][..]),
    ] {
        let constraint = constraints.iter().find(|c| c.name == name).expect(name);
        assert_eq!(constraint.columns.as_slice(), columns);
        assert!(constraint.enforced && constraint.validated);
    }

    let (result, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(table, &multi).map(|_| ()))?;
    let added = env.snapshot().constraints_of(table).into_iter()
        .find(|c| c.name == "c_check3").expect("fourth table-level check");
    assert!(matches!(
        result.outcome.follow_ups.as_slice(),
        [FollowUp::ValidateCheck { table: target, constraint }]
            if *target == table && *constraint == added.oid
    ));
    Ok(())
}

#[test]
fn validate_unique_is_rejected_and_check_validates() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &unique(&["a"])).map(|_| ()))?;
    let err = testing::run(&mut kv, &env, |tx| tx.validate_constraint(t, "t_a_key")).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(err.message, "cannot validate constraint \"t_a_key\" of relation \"t\"");

    let mut chk = ConstraintSpec::new(ConstraintSpecKind::Check {
        expr: StoredExpr::new("(a > 0)"),
        columns: vec!["a".to_string()],
        no_inherit: false,
    });
    chk.not_valid = true;
    let (res, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &chk).map(|_| ()))?;
    assert!(res.outcome.follow_ups.is_empty());
    let c = env.snapshot().constraints_of(t).into_iter().find(|c| c.name == "t_a_check").cloned().expect("check");
    assert!(!c.validated);
    let (res, env) = testing::run(&mut kv, &env, |tx| tx.validate_constraint(t, "t_a_check"))?;
    assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::ValidateCheck { .. })));
    let c = env.snapshot().constraint(c.oid).cloned().expect("check");
    assert!(c.validated);
    Ok(())
}

#[test]
fn not_valid_not_null_is_not_a_fact_until_validated() -> Result<()> {
    // PG 18.7: attnotnull is set by a NOT VALID NOT NULL, but only a validated constraint
    // proves that no row holds NULL (the planner and replica identity ask not_null_proven).
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let mut nn = ConstraintSpec::new(ConstraintSpecKind::NotNull { column: "a".to_string(), no_inherit: false });
    nn.not_valid = true;
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &nn).map(|_| ()))?;
    let snap = env.snapshot();
    assert_eq!(snap.relation(t).and_then(|r| r.column_by_name("a")).map(|c| c.not_null), Some(true));
    assert!(snap.not_null_constraint(t, 2).is_some_and(|c| !c.validated));
    assert!(!snap.not_null_proven(t, 2));
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.validate_constraint(t, "t_a_not_null"))?;
    assert!(env.snapshot().not_null_proven(t, 2));
    Ok(())
}

#[test]
fn not_null_reuse_and_drop() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let mut first = (0, false);
    let mut second = (0, false);
    let (_, env) = testing::run(&mut kv, &env, |tx| {
        first = tx.ensure_not_null(t, 2, None, true)?;
        second = tx.ensure_not_null(t, 2, None, true)?;
        Ok(())
    })?;
    assert!(first.1 && !second.1);
    assert_eq!(first.0, second.0);
    assert_eq!(env.snapshot().constraint(first.0).map(|c| c.name.as_str()), Some("t_a_not_null"));
    let (_, env) = testing::run(&mut kv, &env, |tx| {
        tx.drop_constraint(t, "t_a_not_null", DropBehavior::Restrict, false).map(|_| ())
    })?;
    assert_eq!(env.snapshot().relation(t).and_then(|r| r.column_by_name("a")).map(|c| c.not_null), Some(false));
    Ok(())
}

#[test]
fn alter_constraint_requires_fk() -> Result<()> {
    let (mut kv, env) = setup()?;
    let t = rel_oid(&env, "t");
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &unique(&["a"])).map(|_| ()))?;
    let err = testing::run(&mut kv, &env, |tx| tx.alter_constraint(t, "t_a_key", Some(true), None, None, None)).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(err.message, "constraint \"t_a_key\" of relation \"t\" is not a foreign key constraint");
    Ok(())
}

#[test]
fn unique_index_search_is_set_based() {
    let mut data = CatalogData::default();
    let key = |col: i16| IndexKey {
        column: Some(col),
        expr: None,
        name: format!("c{col}"),
        type_id: TypeId::INT4,
        collation: 0,
        expr_collation: 0,
        opclass: 1978,
        descending: false,
        nulls_first: false,
        stat_target: None,
        opclass_options: Vec::new(),
        entry_collation: 0,
    };
    let mk = |oid: Oid, cols: &[i16], primary: bool, unique: bool| Index { checked_with: 0, filenode: 0,
        tablespace: 0,
        oid,
        name: format!("i{oid}"),
        namespace: PUBLIC,
        table: 20000,
        owner: 10,
        method: IndexMethod::Btree,
        user_am: 0,
        keys: cols.iter().map(|c| key(*c)).collect(),
        n_key_columns: cols.len() as u16,
        unique,
        nulls_not_distinct: false,
        primary,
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
    };
    data.indexes.insert(20010, mk(20010, &[1, 2], false, true));
    data.indexes.insert(20011, mk(20011, &[2, 1], true, true));
    data.indexes.insert(20012, mk(20012, &[1], false, false));
    // PG 18.6 takes the first match in OID order, primary or not (oracle: the older unique index wins).
    assert_eq!(find_unique_index(&data, 20000, &[2, 1], true, false), Some(20010));
    assert_eq!(find_unique_index(&data, 20000, &[1], true, false), None);
    assert_eq!(find_unique_index(&data, 20000, &[1, 1], true, false), None);
    assert_eq!(find_unique_index(&data, 20001, &[1, 2], true, false), None);
}

#[test]
fn opclass_input_types() {
    assert_eq!(opclass_intype(1978), Some(23));
    assert_eq!(opclass_intype(3126), Some(25));
    assert_eq!(opclass_intype(1), None);
    assert!(is_pseudo_opcintype(oids::ANYARRAY));
    assert!(!is_pseudo_opcintype(23));
}

#[test]
fn not_valid_ignored_in_create_table_and_not_enforced_rejected_on_unique() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut spec = table_spec("c", &[("a", TypeId::INT4)]);
    let mut chk = ConstraintSpec::new(ConstraintSpecKind::Check {
        expr: StoredExpr::new("(a > 0)"),
        columns: vec!["a".to_string()],
        no_inherit: false,
    });
    chk.not_valid = true;
    spec.constraints.push(chk);
    let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec).map(|_| ()))?;
    let c = rel_oid(&env, "c");
    let con = env.snapshot().constraints_of(c).into_iter().find(|k| k.kind == ConstraintKind::Check).cloned();
    assert!(con.is_some_and(|k| k.validated));
    let mut bad = unique(&["a"]);
    bad.enforced = false;
    let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(c, &bad).map(|_| ())).err();
    let err = err.expect("must fail");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "UNIQUE constraints cannot be marked NOT ENFORCED");
    Ok(())
}
