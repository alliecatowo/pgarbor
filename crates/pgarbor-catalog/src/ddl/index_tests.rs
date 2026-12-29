use super::*;
use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
use pgarbor_common::MemKv;

use crate::testing;

fn key(col: &str) -> IndexKeySpec {
    IndexKeySpec {
        column: Some(col.to_string()),
        expr: None,
        expr_func_name: None,
        expr_type: None,
        opclass: None,
        opclass_options: Vec::new(),
        collation: None,
        expr_collation: 0,
        descending: false,
        sort_written: false,
        nulls_first: None,
    }
}

fn index_spec(table: Oid, keys: Vec<IndexKeySpec>) -> IndexSpec {
    IndexSpec {
        options: Vec::new(),
        tablespace: None,
        table,
        name: None,
        unique: false,
        nulls_not_distinct: false,
        method: IndexMethod::Btree,
        user_am: 0,
        keys,
        include: Vec::new(),
        predicate: None,
        if_not_exists: false,
        concurrently: false,
        only: false,
    }
}

fn table_spec() -> CreateTableSpec {
    CreateTableSpec {
        options: Vec::new(),
        namespace: 2200,
        name: "t".to_string(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
        constraints: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

/// Bootstrapped catalog with table `public.t(a int4, b text)`; returns the store, the next env and
/// the table OID.
fn setup() -> Result<(MemKv, CatalogEnv, Oid)> {
    let (mut kv, env) = testing::bootstrapped()?;
    let mut created: Option<Oid> = None;
    let spec = table_spec();
    let (_res, env) = testing::run(&mut kv, &env, |t| {
        created = t.create_table(&spec)?.map(|c| c.table);
        Ok(())
    })?;
    Ok((kv, env, created.expect("table oid")))
}

#[test]
fn default_opclass_lookup() -> Result<()> {
    let (mut kv, env) = testing::bootstrapped()?;
    testing::run(&mut kv, &env, |t| {
        assert_eq!(t.default_btree_opclass(23)?, Some(1978));
        assert_eq!(t.default_btree_opclass(25)?, Some(3126));
        assert_eq!(t.default_btree_opclass(1043)?, Some(3126));
        assert_eq!(t.default_btree_opclass(28)?, None);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn create_index_names_and_keys() -> Result<()> {
    let (mut kv, env, tbl) = setup()?;
    let spec = index_spec(tbl, vec![key("a")]);
    let mut out: Option<Oid> = None;
    let (res, env) = testing::run(&mut kv, &env, |t| {
        out = t.create_index(&spec)?;
        Ok(())
    })?;
    let oid = out.expect("index oid");
    let idx = res.snapshot.index(oid).expect("index in snapshot");
    assert_eq!(idx.name, "t_a_idx");
    assert_eq!(idx.keys[0].opclass, 1978);
    assert_eq!(idx.keys[0].collation, 0);
    assert!(res.outcome.follow_ups.contains(&FollowUp::BuildIndex { index: oid, table: tbl }));

    // A second identical index gets the numeric suffix.
    let (res2, env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
    assert_eq!(res2.snapshot.indexes_of(tbl).len(), 2);
    assert!(res2.snapshot.indexes_of(tbl).iter().any(|i| i.name == "t_a_idx1"));
    let _ = env;
    Ok(())
}

#[test]
fn text_key_gets_collation_and_opclass() -> Result<()> {
    let (mut kv, env, tbl) = setup()?;
    let spec = index_spec(tbl, vec![key("b")]);
    let (res, _env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
    let idx = res.snapshot.indexes_of(tbl)[0];
    assert_eq!(idx.name, "t_b_idx");
    assert_eq!(idx.keys[0].opclass, 3126);
    assert_eq!(idx.keys[0].collation, 100);
    Ok(())
}

#[test]
fn descending_nulls_last_indoption() -> Result<()> {
    let (mut kv, env, tbl) = setup()?;
    let mut k = key("a");
    k.descending = true;
    k.nulls_first = Some(false);
    let spec = index_spec(tbl, vec![k]);
    let (res, _env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
    assert_eq!(res.snapshot.indexes_of(tbl)[0].keys[0].indoption(), 1);
    Ok(())
}

#[test]
fn include_column_naming() -> Result<()> {
    let (mut kv, env, tbl) = setup()?;
    let mut spec = index_spec(tbl, vec![key("a")]);
    spec.include = vec!["a".to_string()];
    let (res, _env) = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))?;
    assert_eq!(res.snapshot.indexes_of(tbl)[0].name, "t_a_a1_idx");
    Ok(())
}

#[test]
fn create_index_errors() -> Result<()> {
    let (mut kv, env, tbl) = setup()?;

    let err = testing::run(&mut kv, &env, |t| t.create_index(&index_spec(tbl, vec![key("nosuch")])).map(|_| ()))
        .err()
        .expect("unknown column must fail");
    assert_eq!(err.sqlstate.code(), "42703");

    let err = testing::run(&mut kv, &env, |t| t.create_index(&index_spec(tbl, vec![key("xmin")])).map(|_| ()))
        .err()
        .expect("xid has no btree opclass");
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "data type xid has no default operator class for access method \"btree\"");

    let mut k = key("a");
    k.collation = Some(100);
    let err = testing::run(&mut kv, &env, |t| t.create_index(&index_spec(tbl, vec![k])).map(|_| ()))
        .err()
        .expect("collation on integer must fail");
    assert_eq!(err.sqlstate.code(), "42804");
    assert_eq!(err.message, "collations are not supported by type integer");

    let mut spec = index_spec(tbl, vec![key("a")]);
    spec.method = IndexMethod::Gin;
    let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
        .err()
        .expect("gin has no class for integers");
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "data type integer has no default operator class for access method \"gin\"");
    // The parameters of a BRIN operator class are checked against what the class declares.
    spec.method = IndexMethod::Brin;
    spec.keys[0].opclass = index_am::builtin_opclass_rows().iter().find(|r| r.name == "int4_bloom_ops").map(|r| r.oid);
    spec.keys[0].opclass_options = vec![("false_positive_rate".to_string(), "0.26".to_string())];
    let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
        .err()
        .expect("rate out of range");
    assert_eq!(err.message, "value 0.26 out of bounds for option \"false_positive_rate\"");
    assert_eq!(err.detail.as_deref(), Some("Valid values are between \"0.000100\" and \"0.250000\"."));
    spec.keys[0].opclass = index_am::builtin_opclass_rows().iter().find(|r| r.name == "int4_minmax_ops").map(|r| r.oid);
    let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
        .err()
        .expect("minmax has no parameters");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "operator class int4_minmax_ops has no options");

    let mut spec = index_spec(tbl, vec![key("a")]);
    spec.options = vec!["fillfactor=5".to_string()];
    let err = testing::run(&mut kv, &env, |t| t.create_index(&spec).map(|_| ()))
        .err()
        .expect("fillfactor out of range");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "value 5 out of bounds for option \"fillfactor\"");
    assert_eq!(err.detail.as_deref(), Some("Valid values are between \"10\" and \"100\"."));
    Ok(())
}

#[test]
fn btree_option_validation() {
    let ok = index_am::validate_options(IndexMethod::Btree, &["fillfactor=70".to_string()]).ok().expect("valid");
    assert_eq!(ok, vec!["fillfactor=70".to_string()]);
    let bare = index_am::validate_options(IndexMethod::Btree, &["deduplicate_items".to_string()]).ok().expect("bare bool");
    assert_eq!(bare, vec!["deduplicate_items=true".to_string()]);
    let off = index_am::validate_options(IndexMethod::Btree, &["deduplicate_items=off".to_string()]).ok().expect("bool word");
    assert_eq!(off, vec!["deduplicate_items=off".to_string()]);
    let e = index_am::validate_options(IndexMethod::Btree, &["deduplicate_items=maybe".to_string()]).err().expect("bad bool");
    assert_eq!(e.sqlstate.code(), "22023");
    let e = index_am::validate_options(IndexMethod::Btree, &["nope=1".to_string()]).err().expect("unknown");
    assert_eq!(e.message, "unrecognized parameter \"nope\"");
    let e = index_am::validate_options(IndexMethod::Btree, &["fillfactor=5".to_string()]).err().expect("range");
    assert_eq!(e.detail.as_deref(), Some("Valid values are between \"10\" and \"100\"."));
}

#[test]
fn rename_and_alter_options() -> Result<()> {
    let (mut kv, env, tbl) = setup()?;
    let spec = index_spec(tbl, vec![key("a")]);
    let mut out: Option<Oid> = None;
    let (_res, env) = testing::run(&mut kv, &env, |t| {
        out = t.create_index(&spec)?;
        Ok(())
    })?;
    let oid = out.expect("index oid");
    let set = vec!["fillfactor=80".to_string()];
    let (res, env) = testing::run(&mut kv, &env, |t| t.alter_index_options(oid, &set, &[]))?;
    assert_eq!(res.snapshot.index(oid).expect("index").options, vec!["fillfactor=80".to_string()]);
    let (res, _env) = testing::run(&mut kv, &env, |t| t.rename_index(oid, "t_a_renamed"))?;
    assert_eq!(res.snapshot.index(oid).expect("index").name, "t_a_renamed");
    Ok(())
}
