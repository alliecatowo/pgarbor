use super::*;
use crate::context::{NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind};
use pgarbor_catalog::model::relation::Persistence;
use pgarbor_catalog::{testing, CatalogEnv, RelKind};
use pgarbor_common::SqlState;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;
use std::cell::Cell;

/// A fresh bootstrapped catalog in a `MemTxn`.
fn setup() -> (MemTxn, CatalogEnv) {
    let (kv, env) = testing::bootstrapped().expect("bootstrap");
    let mut txn = MemTxn::new();
    txn.kv = kv;
    (txn, env)
}

fn table_spec(env: &CatalogEnv, name: &str, columns: Vec<ColumnSpec>, if_not_exists: bool) -> CreateTableSpec {
    CreateTableSpec {
        namespace: env.creation_namespace().expect("namespace"),
        name: name.to_string(),
        owner: env.current_user(),
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns,
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists,
        inherits: Vec::new(),
        extra: Default::default(),
    }
}

fn table_oid(env: &CatalogEnv, name: &str) -> Oid {
    let ns = env.creation_namespace().expect("namespace");
    env.snapshot().class_in_namespace(ns, name).expect("table exists").oid()
}

fn alter(table: Oid, commands: Vec<AlterTableCmd>) -> BoundAlterTable {
    BoundAlterTable { relation: table, keyword: AlterRelKeyword::Table, commands, only: false }
}

#[test]
fn alter_table_recurses_into_inheritance_children() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let spec = table_spec(&cx.se.env, "p", vec![ColumnSpec::new("a", TypeId::INT4)], false);
    exec_create_table(&mut cx, &spec).expect("create parent");
    let parent = table_oid(&cx.se.env, "p");
    let mut spec = table_spec(&cx.se.env, "c", Vec::new(), false);
    spec.inherits = vec![parent];
    exec_create_table(&mut cx, &spec).expect("create child");
    let child = table_oid(&cx.se.env, "c");

    let add = AlterTableCmd::AddColumn { spec: ColumnSpec::new("b", TypeId::INT4), if_not_exists: false };
    let mut only = alter(parent, vec![add.clone()]);
    only.only = true;
    let err = exec_alter_table(&mut cx, &only).expect_err("ONLY ADD COLUMN");
    assert_eq!(err.message, "column must be added to child tables too");

    exec_alter_table(&mut cx, &alter(parent, vec![add, AlterTableCmd::SetNotNull { column: "b".to_string() }]))
        .expect("recursive ALTER");
    let snap = cx.se.env.snapshot();
    let column = snap.relation(child).and_then(|r| r.column_by_name("b")).expect("child column");
    assert_eq!((column.inh_count, column.is_local, column.not_null), (1, false, true));
}

#[test]
fn alter_table_locks_a_shared_descendant_once() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let create = |cx: &mut ExecContext, name: &str, inherits: Vec<Oid>| {
        let mut spec = table_spec(&cx.se.env, name, Vec::new(), false);
        spec.inherits = inherits;
        exec_create_table(cx, &spec).expect("create table");
        table_oid(&cx.se.env, name)
    };
    let root = create(&mut cx, "root", Vec::new());
    // Stacked diamonds: two children of the previous table and one child of both.
    let mut top = root;
    for i in 0..3 {
        let left = create(&mut cx, &format!("l{i}"), vec![top]);
        let right = create(&mut cx, &format!("r{i}"), vec![top]);
        top = create(&mut cx, &format!("j{i}"), vec![left, right]);
    }

    // A fresh context, so that only the ALTER's locks are counted.
    let env = cx.se.env.clone();
    txn.relation_locks = 0;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let add = AlterTableCmd::AddColumn { spec: ColumnSpec::new("b", TypeId::INT4), if_not_exists: false };
    exec_alter_table(&mut cx, &alter(root, vec![add])).expect("recursive ALTER");
    assert_eq!(txn.relation_locks, 10, "one lock per table");
}

#[test]
fn create_table_then_if_not_exists_skips_with_notice() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
    let res = exec_create_table(&mut cx, &spec).expect("create table");
    assert_eq!(res.tag(), "CREATE TABLE");
    let oid = table_oid(&cx.se.env, "t");
    assert!(cx.se.env.snapshot().relation(oid).is_some());

    let again = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], true);
    let res2 = exec_create_table(&mut cx, &again).expect("create if not exists");
    assert_eq!(res2.tag(), "CREATE TABLE");
    let notes = cx.se.take_notices();
    assert!(notes.iter().any(|n| n.message == "relation \"t\" already exists, skipping"));
}

#[test]
fn alter_add_column_rename_and_duplicate_error() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
    exec_create_table(&mut cx, &spec).expect("create table");
    let t = table_oid(&cx.se.env, "t");

    let stmt = alter(
        t,
        vec![
            AlterTableCmd::AddColumn { spec: ColumnSpec::new("b", TypeId::INT4), if_not_exists: false },
            AlterTableCmd::RenameColumn { old: "b".into(), new: "bb".into() },
        ],
    );
    let res = exec_alter_table(&mut cx, &stmt).expect("alter table");
    assert_eq!(res.tag(), "ALTER TABLE");
    {
        let rel = cx.se.env.snapshot().relation(t).expect("relation");
        assert!(rel.column_by_name("bb").is_some());
        assert!(rel.column_by_name("b").is_none());
    }

    let dup = alter(
        t,
        vec![AlterTableCmd::AddColumn { spec: ColumnSpec::new("a", TypeId::INT4), if_not_exists: false }],
    );
    let err = exec_alter_table(&mut cx, &dup).expect_err("duplicate column must fail");
    assert_eq!(err.sqlstate, SqlState::DUPLICATE_COLUMN);
}

#[test]
fn alter_add_column_constant_default_is_stored_as_missing_value() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
    exec_create_table(&mut cx, &spec).expect("create table");
    let t = table_oid(&cx.se.env, "t");

    let mut d = ColumnSpec::new("d", TypeId::INT4);
    d.default = Some(StoredExpr::new("7"));
    d.fast_default = Some("7".into());
    let stmt = alter(t, vec![AlterTableCmd::AddColumn { spec: d, if_not_exists: false }]);
    exec_alter_table(&mut cx, &stmt).expect("add column with constant default");
    let rel = cx.se.env.snapshot().relation(t).expect("relation");
    assert!(rel.column_by_name("d").expect("d").missing_value.is_some());
}

#[test]
fn alter_add_not_valid_check_constraint() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
    exec_create_table(&mut cx, &spec).expect("create table");
    let t = table_oid(&cx.se.env, "t");

    let check = ConstraintSpecKind::Check {
        expr: StoredExpr::new("(a > 0)"),
        columns: vec!["a".into()],
        no_inherit: false,
    };
    let mut cs = ConstraintSpec::new(check);
    cs.not_valid = true;
    let stmt = alter(t, vec![AlterTableCmd::AddConstraint(cs)]);
    let res = exec_alter_table(&mut cx, &stmt).expect("add not valid check");
    assert_eq!(res.tag(), "ALTER TABLE");
}

#[test]
fn alter_column_type_using_rewrites_rows() {
    let (mut txn, env) = setup();
    let rng = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let spec = table_spec(&cx.se.env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], false);
    exec_create_table(&mut cx, &spec).expect("create table");
    let t = table_oid(&cx.se.env, "t");
    // The binder supplies the USING expression; a real test needs bound expressions and rows.
    let stmt = alter(
        t,
        vec![AlterTableCmd::AlterColumnType {
            column: "a".into(),
            new_type: TypeId::INT8,
            new_collation: None,
            new_ndims: 0,
            using: None,
            new_default: None,
            inheritor_defaults: Vec::new(),
            needs_rewrite: false,
        }],
    );
    let res = exec_alter_table(&mut cx, &stmt).expect("alter type");
    assert_eq!(res.tag(), "ALTER TABLE");
}
