use super::*;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
use crate::testing;
use pgarbor_types::oids;
use pgarbor_types::TypeId;

fn expect_err<T>(r: Result<T>) -> PgError {
    match r {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    }
}

fn view_spec(name: &str, columns: Vec<ColumnSpec>, or_replace: bool) -> ViewSpec {
    ViewSpec {
        tablespace: None,
        namespace: PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        columns,
        query: StoredExpr::new(" SELECT 1 AS a;"),
        or_replace,
        materialized: false,
        access_method: None,
        populated: true,
        options: Vec::new(),
        check_option: None,
        if_not_exists: false,
    }
}

fn int_col(name: &str) -> ColumnSpec {
    ColumnSpec::new(name, TypeId::INT4)
}

#[test]
fn bool_parsing_follows_pg() {
    assert_eq!(parse_pg_bool("TRUE"), Some(true));
    assert_eq!(parse_pg_bool("of"), Some(false));
    assert_eq!(parse_pg_bool("yes"), Some(true));
    assert_eq!(parse_pg_bool("maybe"), None);
}

#[test]
fn option_validation_messages() {
    let e = expect_err(normalize_view_option("security_barrier", Some("x")));
    assert_eq!(e.sqlstate.code(), "22023");
    assert_eq!(e.message, "invalid value for boolean option \"security_barrier\": x");
    let e = expect_err(normalize_view_option("check_option", Some("bogus")));
    assert_eq!(e.message, "invalid value for enum option \"check_option\": bogus");
    assert_eq!(e.detail.as_deref(), Some("Valid values are \"local\" and \"cascaded\"."));
    let e = expect_err(normalize_view_option("fillfactor", Some("70")));
    assert_eq!(e.message, "unrecognized parameter \"fillfactor\"");
    let ok = normalize_view_option("security_invoker", None).ok();
    assert_eq!(ok, Some(("security_invoker".to_string(), "true".to_string())));
    let off = normalize_view_option("security_barrier", Some("off")).ok();
    assert_eq!(off, Some(("security_barrier".to_string(), "off".to_string())));
}

#[test]
fn quoting_and_collation_labels() {
    assert_eq!(quote_ident("mv"), "mv");
    assert_eq!(quote_ident("My View"), "\"My View\"");
    assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
}

#[test]
fn duplicate_columns_are_rejected() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_view(&view_spec("none", vec![], false)).map(|_| ()))?;
    let dup = vec![int_col("a"), int_col("a")];
    let e = expect_err(testing::run(&mut kv, &env, |t| t.create_view(&view_spec("v", dup, false)).map(|_| ())));
    assert_eq!(e.sqlstate.code(), "42701");
    assert_eq!(e.message, "column \"a\" specified more than once");
    Ok(())
}

#[test]
fn create_then_or_replace_appends_column_and_keeps_oid() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (res, env) = testing::run(&mut kv, &env, |t| {
        t.create_view(&view_spec("v", vec![int_col("a")], false)).map(|_| ())
    })?;
    let oid = match res.outcome.created.first() {
        Some(addr) => addr.oid,
        None => panic!("view was not recorded as created"),
    };
    let cols = vec![int_col("a"), int_col("c")];
    let (res2, _env2) = testing::run(&mut kv, &env, |t| t.create_view(&view_spec("v", cols, true)).map(|_| ()))?;
    let rel = match res2.snapshot.relation(oid) {
        Some(r) => r.clone(),
        None => panic!("view disappeared after replace"),
    };
    assert_eq!(rel.columns.len(), 2);
    assert_eq!(rel.columns[1].attnum, 2);
    assert_eq!(rel.columns[1].name, "c");
    Ok(())
}

#[test]
fn or_replace_rename_fewer_and_type_change_errors() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        t.create_view(&view_spec("zz_v", vec![int_col("a")], false)).map(|_| ())
    })?;
    let renamed = vec![int_col("b")];
    let e = expect_err(testing::run(&mut kv, &env, |t| t.create_view(&view_spec("zz_v", renamed, true)).map(|_| ())));
    assert_eq!(e.sqlstate.code(), "42P16");
    assert_eq!(e.message, "cannot change name of view column \"a\" to \"b\"");
    assert_eq!(
        e.hint.as_deref(),
        Some("Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead.")
    );
    let typed = vec![ColumnSpec::new("a", TypeId::of(oids::INT8))];
    let e = expect_err(testing::run(&mut kv, &env, |t| t.create_view(&view_spec("zz_v", typed, true)).map(|_| ())));
    assert_eq!(e.message, "cannot change data type of view column \"a\" from integer to bigint");
    let e = expect_err(testing::run(&mut kv, &env, |t| {
        t.create_view(&view_spec("zz_v", vec![], true)).map(|_| ())
    }));
    assert_eq!(e.sqlstate.code(), "42P16");
    Ok(())
}

#[test]
fn or_replace_over_a_table_is_not_a_view() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let table = CreateTableSpec {
        namespace: PUBLIC_NAMESPACE,
        name: "t".to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![int_col("a")],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table).map(|_| ()))?;
    let e = expect_err(testing::run(&mut kv, &env, |t| {
        t.create_view(&view_spec("t", vec![int_col("a")], true)).map(|_| ())
    }));
    assert_eq!(e.sqlstate.code(), "42809");
    assert_eq!(e.message, "\"t\" is not a view");
    Ok(())
}

#[test]
fn matview_create_queues_populate_and_no_data_refresh_drops_data() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut mv = view_spec("mv", vec![int_col("a")], false);
    mv.materialized = true;
    let (res, env) = testing::run(&mut kv, &env, |t| t.create_view(&mv).map(|_| ()))?;
    let oid = match res.outcome.created.first() {
        Some(addr) => addr.oid,
        None => panic!("matview was not recorded as created"),
    };
    assert!(res.outcome.follow_ups.contains(&FollowUp::PopulateMatView { relation: oid }));
    let (res2, _env2) = testing::run(&mut kv, &env, |t| t.refresh_matview(oid, false))?;
    assert!(res2.outcome.follow_ups.contains(&FollowUp::DropRelationData { relation: oid }));
    Ok(())
}

#[test]
fn alter_view_rejects_unknown_option() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    let (res, env) = testing::run(&mut kv, &env, |t| {
        t.create_view(&view_spec("v", vec![int_col("a")], false)).map(|_| ())
    })?;
    let oid = match res.outcome.created.first() {
        Some(addr) => addr.oid,
        None => panic!("view was not recorded as created"),
    };
    let set = vec!["fillfactor=70".to_string()];
    let e = expect_err(testing::run(&mut kv, &env, |t| t.set_view_options(oid, &set, &[])));
    assert_eq!(e.sqlstate.code(), "22023");
    assert_eq!(e.message, "unrecognized parameter \"fillfactor\"");
    Ok(())
}
