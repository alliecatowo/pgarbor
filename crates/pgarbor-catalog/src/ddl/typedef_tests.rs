use super::*;
use crate::testing;
use pgarbor_common::MemKv;
use pgarbor_types::TypeId;

const PUBLIC: Oid = crate::builtin::PUBLIC_NAMESPACE;
const ME: Oid = crate::builtin::BOOTSTRAP_SUPERUSER;

fn el(oid: Oid, label: &str, order: f32) -> EnumLabelDef {
    EnumLabelDef { oid, label: label.to_string(), sort_order: order }
}

fn enum_spec(name: &str, labels: &[&str]) -> CreateEnumSpec {
    CreateEnumSpec {
        namespace: PUBLIC,
        name: name.to_string(),
        owner: ME,
        labels: labels.iter().map(|s| s.to_string()).collect(),
    }
}

fn mk_enum(kv: &mut MemKv, env: &CatalogEnv, name: &str, labels: &[&str]) -> Result<(Oid, CatalogEnv)> {
    let mut oid = 0;
    let spec = enum_spec(name, labels);
    let (_res, env) = testing::run(kv, env, |t| {
        oid = t.create_enum(&spec)?;
        Ok(())
    })?;
    Ok((oid, env))
}

fn orders(env: &CatalogEnv, ty: Oid) -> Vec<(String, f32)> {
    match &env.snapshot().type_obj(ty).unwrap().def {
        TypeDef::Enum { labels } => labels.iter().map(|l| (l.label.clone(), l.sort_order)).collect(),
        _ => panic!("not an enum"),
    }
}

#[test]
fn slot_append_before_after() {
    let labels = vec![el(1, "a", 1.0), el(2, "b", 2.0)];
    assert_eq!(compute_enum_slot(&labels, &EnumPosition::Append).unwrap(), EnumSlot::Order(3.0));
    assert_eq!(compute_enum_slot(&[], &EnumPosition::Append).unwrap(), EnumSlot::Order(1.0));
    assert_eq!(
        compute_enum_slot(&labels, &EnumPosition::Before("a".into())).unwrap(),
        EnumSlot::Order(0.0)
    );
    assert_eq!(
        compute_enum_slot(&labels, &EnumPosition::After("b".into())).unwrap(),
        EnumSlot::Order(3.0)
    );
    assert_eq!(
        compute_enum_slot(&labels, &EnumPosition::Before("b".into())).unwrap(),
        EnumSlot::Order(1.5)
    );
    assert_eq!(
        compute_enum_slot(&labels, &EnumPosition::After("a".into())).unwrap(),
        EnumSlot::Order(1.5)
    );
    let e = compute_enum_slot(&labels, &EnumPosition::Before("zz".into())).unwrap_err();
    assert_eq!(e.sqlstate.code(), "22023");
    assert_eq!(e.message, "\"zz\" is not an existing enum label");
}

#[test]
fn slot_precision_exhausted_renumbers() {
    let a = 1.0f32;
    let b = f32::from_bits(a.to_bits() + 1);
    let labels = vec![el(1, "a", a), el(2, "b", b)];
    assert_eq!(compute_enum_slot(&labels, &EnumPosition::After("a".into())).unwrap(), EnumSlot::Renumber);
}

#[test]
fn create_enum_orders_and_errors() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (e, env) = mk_enum(&mut kv, &env, "e", &["a", "b", "c"])?;
    assert_eq!(
        orders(&env, e),
        vec![("a".to_string(), 1.0), ("b".to_string(), 2.0), ("c".to_string(), 3.0)]
    );

    let dup = enum_spec("d", &["a", "b", "a"]);
    let err = testing::run(&mut kv, &env, |t| t.create_enum(&dup).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate.code(), "23505");
    assert_eq!(
        err.message,
        "duplicate key value violates unique constraint \"pg_enum_typid_label_index\""
    );

    let long = "x".repeat(64);
    let bad = enum_spec("l", &[long.as_str()]);
    let err = testing::run(&mut kv, &env, |t| t.create_enum(&bad).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42602");

    // The empty label is legal.
    let (z, env) = mk_enum(&mut kv, &env, "z", &["", "a"])?;
    assert_eq!(orders(&env, z), vec![("".to_string(), 1.0), ("a".to_string(), 2.0)]);

    let again = enum_spec("e", &["q"]);
    let err = testing::run(&mut kv, &env, |t| t.create_enum(&again).map(|_| ())).unwrap_err();
    assert_eq!(err.message, "type \"e\" already exists");
    Ok(())
}

#[test]
fn add_and_rename_enum_values() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (e, env) = mk_enum(&mut kv, &env, "e", &["a", "b"])?;

    let (_r, env) = testing::run(&mut kv, &env, |t| {
        assert!(t.add_enum_value(e, "z", &EnumPosition::Before("a".into()), false)?);
        Ok(())
    })?;
    assert_eq!(
        orders(&env, e),
        vec![("z".to_string(), 0.0), ("a".to_string(), 1.0), ("b".to_string(), 2.0)]
    );

    let (_r, env) = testing::run(&mut kv, &env, |t| {
        t.add_enum_value(e, "m", &EnumPosition::After("a".into()), false)?;
        t.add_enum_value(e, "end", &EnumPosition::Append, false)?;
        Ok(())
    })?;
    let o = orders(&env, e);
    assert_eq!(o.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), vec!["z", "a", "m", "b", "end"]);
    assert_eq!(o[2].1, 1.5);
    assert_eq!(o[4].1, 3.0);

    let (res, env) = testing::run(&mut kv, &env, |t| {
        assert!(!t.add_enum_value(e, "a", &EnumPosition::Append, true)?);
        Ok(())
    })?;
    assert_eq!(res.outcome.notices.len(), 1);
    assert_eq!(res.outcome.notices[0].message, "enum label \"a\" already exists, skipping");

    let err = testing::run(&mut kv, &env, |t| t.add_enum_value(e, "a", &EnumPosition::Append, false).map(|_| ()))
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42710");
    let err = testing::run(&mut kv, &env, |t| {
        t.add_enum_value(e, "q", &EnumPosition::After("zz".into()), false).map(|_| ())
    })
    .unwrap_err();
    assert_eq!(err.sqlstate.code(), "22023");

    let err = testing::run(&mut kv, &env, |t| t.rename_enum_value(e, "a", "b")).unwrap_err();
    assert_eq!(err.message, "enum label \"b\" already exists");
    let err = testing::run(&mut kv, &env, |t| t.rename_enum_value(e, "nope", "x")).unwrap_err();
    assert_eq!(err.message, "\"nope\" is not an existing enum label");
    let (_r, env) = testing::run(&mut kv, &env, |t| t.rename_enum_value(e, "a", "aa"))?;
    assert!(orders(&env, e).iter().any(|(l, _)| l == "aa"));
    Ok(())
}

#[test]
fn many_inserts_renumber() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (e, mut env) = mk_enum(&mut kv, &env, "e", &["a", "b"])?;
    // Keep inserting right after "a": the gap halves every time until f32 runs out.
    for i in 0..40 {
        let label = format!("n{i}");
        let (_r, next) = testing::run(&mut kv, &env, |t| {
            t.add_enum_value(e, &label, &EnumPosition::After("a".into()), false).map(|_| ())
        })?;
        env = next;
    }
    let o = orders(&env, e);
    assert_eq!(o.len(), 42);
    assert_eq!(o[0].0, "a");
    assert_eq!(o[41].0, "b");
    for w in o.windows(2) {
        assert!(w[0].1 < w[1].1);
    }
    Ok(())
}

#[test]
fn domain_constraint_names() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateDomainSpec {
        namespace: PUBLIC,
        name: "d".into(),
        owner: ME,
        base: TypeId::INT4,
        collation: None,
        default: None,
        not_null: Some(None),
        checks: vec![
            DomainConstraintSpec { name: None, expr: StoredExpr::new("(VALUE > 0)"), not_valid: false },
            DomainConstraintSpec { name: None, expr: StoredExpr::new("(VALUE < 10)"), not_valid: true },
        ],
        ndims: 0,
    };
    let mut d = 0;
    let (_r, env) = testing::run(&mut kv, &env, |t| {
        d = t.create_domain(&spec)?;
        Ok(())
    })?;
    let snap = env.snapshot();
    let mut names: Vec<(String, bool)> =
        snap.domain_constraints(d).iter().map(|c| (c.name.clone(), c.validated)).collect();
    names.sort();
    assert_eq!(
        names,
        vec![("d_check".to_string(), true), ("d_check1".to_string(), false), ("d_not_null".to_string(), true)]
    );
    match &snap.type_obj(d).unwrap().def {
        TypeDef::Domain { not_null, base, .. } => {
            assert!(*not_null);
            assert_eq!(base.oid, 23);
        }
        _ => panic!("not a domain"),
    }

    // Duplicate explicit name, missing drop, enum is not a domain.
    let c3 = DomainConstraintSpec { name: Some("c3".into()), expr: StoredExpr::new("(VALUE <> 5)"), not_valid: false };
    let (_r, env) = testing::run(&mut kv, &env, |t| t.add_domain_constraint(d, &c3).map(|_| ()))?;
    let err = testing::run(&mut kv, &env, |t| t.add_domain_constraint(d, &c3).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42710");
    assert_eq!(err.message, "constraint \"c3\" for domain \"d\" already exists");
    let err = testing::run(&mut kv, &env, |t| {
        t.drop_domain_constraint(d, "nosuch", false, DropBehavior::Restrict).map(|_| ())
    })
    .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "constraint \"nosuch\" of domain \"d\" does not exist");
    let (res, env) = testing::run(&mut kv, &env, |t| {
        assert!(!t.drop_domain_constraint(d, "nosuch", true, DropBehavior::Restrict)?);
        Ok(())
    })?;
    assert_eq!(res.outcome.notices[0].message, "constraint \"nosuch\" of domain \"d\" does not exist, skipping");

    let (e, env) = mk_enum(&mut kv, &env, "e", &["a"])?;
    let err = testing::run(&mut kv, &env, |t| t.alter_domain_default(e, None)).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(err.message, "e is not a domain");

    // DROP NOT NULL / SET NOT NULL round trip.
    let (_r, env) = testing::run(&mut kv, &env, |t| t.alter_domain_not_null(d, false, None).map(|_| ()))?;
    assert!(env.snapshot().domain_constraints(d).iter().all(|c| c.kind != ConstraintKind::NotNull));
    let (_r, env) = testing::run(&mut kv, &env, |t| t.alter_domain_not_null(d, true, None).map(|_| ()))?;
    assert!(env.snapshot().domain_constraints(d).iter().any(|c| c.name == "d_not_null"));
    Ok(())
}

#[test]
fn composite_has_no_system_columns() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateCompositeSpec {
        namespace: PUBLIC,
        name: "c".into(),
        owner: ME,
        attributes: vec![
            ColumnSpec::new("a", TypeId::INT4),
            ColumnSpec::new("b", TypeId::TEXT),
            ColumnSpec::new("xmin", TypeId::INT4),
        ],
    };
    let mut rel = 0;
    let (_r, env) = testing::run(&mut kv, &env, |t| {
        rel = t.create_composite(&spec)?;
        Ok(())
    })?;
    let r = env.snapshot().relation(rel).unwrap();
    assert_eq!(r.kind, RelKind::CompositeType);
    assert_eq!(r.columns.len(), 3);
    assert!(r.columns.iter().all(|c| c.attnum > 0));
    assert!(r.rowtype != 0 && r.array_type != 0);

    let dup = CreateCompositeSpec {
        namespace: PUBLIC,
        name: "c2".into(),
        owner: ME,
        attributes: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("a", TypeId::INT4)],
    };
    let err = testing::run(&mut kv, &env, |t| t.create_composite(&dup).map(|_| ())).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42701");
    Ok(())
}

#[test]
fn array_type_moved_out_of_the_way() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (e, env) = mk_enum(&mut kv, &env, "e", &["a"])?;
    let (u, env) = mk_enum(&mut kv, &env, "_e", &["a"])?;
    let snap = env.snapshot();
    assert_eq!(snap.type_obj(e).unwrap().array_type_name.as_deref(), Some("__e"));
    assert_eq!(snap.type_obj(u).unwrap().array_type_name.as_deref(), Some("__e_1"));
    Ok(())
}

#[test]
fn rename_type_rechooses_array_name() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (e, env) = mk_enum(&mut kv, &env, "e", &["a"])?;
    let (_r, env) = testing::run(&mut kv, &env, |t| t.rename_type(e, "f", &NoRewrite))?;
    let t = env.snapshot().type_obj(e).unwrap();
    assert_eq!(t.name, "f");
    assert_eq!(t.array_type_name, None);
    // Renaming to the name of one's own array keeps the moved array name.
    let (_r, env) = testing::run(&mut kv, &env, |t| t.rename_type(e, "_f", &NoRewrite))?;
    let t = env.snapshot().type_obj(e).unwrap();
    assert_eq!(t.name, "_f");
    assert_eq!(t.array_type_name.as_deref(), Some("__f"));
    Ok(())
}
