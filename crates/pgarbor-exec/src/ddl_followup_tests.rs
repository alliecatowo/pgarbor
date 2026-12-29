use super::*;
use crate::context::{NoGuc, NoServices};
use crate::ddl_table::{exec_alter_table, exec_create_table};
use crate::memtxn::MemTxn;
use crate::txn::ExecTxn;
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, GeneratedSpec, SELF_REL,
};
use pgarbor_catalog::model::relation::{GeneratedKind, Persistence};
use pgarbor_catalog::model::ObjectAddress;
use pgarbor_catalog::{RelKind, StoredExpr};
use pgarbor_types::TypeId;
use pgarbor_common::SqlState;
use pgarbor_sql::ir::{AlterRelKeyword, AlterTableCmd, BoundAlterTable};
use pgarbor_types::context::IoConfig;
use std::cell::Cell;

fn seq_params(name: &str) -> SequenceParams {
    SequenceParams { name: name.to_string(), increment: 1, min_value: 1, max_value: i64::MAX, start: 1, cache: 1, cycle: false }
}

#[test]
fn restart_then_drop_sequence_state() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(7u128);
    let mut txn = MemTxn::new();
    txn.seq_create(20000, &seq_params("s"))?;
    {
        let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        run_followups(&mut cx, &[FollowUp::RestartSequence { sequence: 20000, value: 5 }], None, &[])?;
    }
    assert_eq!(txn.seq_state(20000)?.last_value, 5);
    {
        let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        run_followups(&mut cx, &[FollowUp::DropSequenceState { sequence: 20000 }], None, &[])?;
    }
    assert!(txn.seq_state(20000).is_err());
    Ok(())
}

#[test]
fn create_sequence_state_for_unknown_sequence_is_vanished() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(7u128);
    let mut txn = MemTxn::new();
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let err = match run_followups(&mut cx, &[FollowUp::CreateSequenceState { sequence: 999_999 }], None, &[]) {
        Ok(()) => return Err(PgError::internal("expected a cache lookup failure")),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.code(), "XX000");
    assert!(err.message.contains("cache lookup failed for relation 999999"));
    Ok(())
}

#[test]
fn generated_rewrite_reports_check_violation_on_existing_row() -> Result<()> {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let namespace = env.creation_namespace()?;
    let owner = env.current_user();
    let rng = Cell::new(7u128);
    let mut txn = MemTxn::new();
    txn.kv = kv;
    let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);

    let mut generated = ColumnSpec::new("b", TypeId::INT4);
    generated.generated = Some(GeneratedSpec {
        kind: GeneratedKind::Stored,
        expr: StoredExpr::new("a * 2").with_deps(vec![ObjectAddress::column(SELF_REL, 1)]),
    });
    let mut check = ConstraintSpec::new(ConstraintSpecKind::Check {
        expr: StoredExpr::new("b < 50").with_deps(vec![ObjectAddress::column(SELF_REL, 2)]),
        columns: vec!["b".into()],
        no_inherit: false,
    });
    check.name = Some("b_range".into());
    exec_create_table(&mut cx, &CreateTableSpec {
        namespace,
        name: "generated_test".into(),
        owner,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::INT4), generated],
        constraints: vec![check],
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    })?;
    let table = cx.se.env.snapshot().class_in_namespace(namespace, "generated_test")
        .ok_or_else(|| PgError::internal("test table missing"))?.oid();
    let old_row = [Datum::Int4(10), Datum::Int4(20)];
    with_executor(&mut cx, |ex| {
        let td = tabledesc::build_table_desc(ex.se(), table)?;
        rowstore::write_row(ex, &td, 1, &old_row)
    })?;

    let alter = |sql: &str| BoundAlterTable {
        relation: table,
        keyword: AlterRelKeyword::Table,
        only: false,
        commands: vec![AlterTableCmd::SetExpression {
            column: "b".into(),
            expr: StoredExpr::new(sql).with_deps(vec![ObjectAddress::column(table, 1)]),
        }],
    };
    let err = exec_alter_table(&mut cx, &alter("a * 100")).expect_err("rewrite must reject the new value");
    assert_eq!(err.sqlstate, SqlState::CHECK_VIOLATION);
    assert_eq!(err.message, "check constraint \"b_range\" of relation \"generated_test\" is violated by some row");
    assert_eq!(err.constraint.as_deref(), Some("b_range"));
    assert_eq!(err.detail, None);
    assert_eq!(err.position, None);
    with_executor(&mut cx, |ex| {
        let td = tabledesc::build_table_desc(ex.se(), table)?;
        assert_eq!(rowstore::get_row(ex, &td, 1)?, Some(old_row.to_vec()));
        Ok(())
    })?;

    exec_alter_table(&mut cx, &alter("a * 3"))?;
    with_executor(&mut cx, |ex| {
        let td = tabledesc::build_table_desc(ex.se(), table)?;
        assert_eq!(rowstore::get_row(ex, &td, 1)?, Some(vec![Datum::Int4(10), Datum::Int4(30)]));
        Ok(())
    })
}

#[test]
fn slot_index_is_one_based() -> Result<()> {
    assert_eq!(slot_index(1)?, 0);
    assert_eq!(slot_index(3)?, 2);
    assert!(slot_index(0).is_err());
    assert!(slot_index(-1).is_err());
    Ok(())
}

#[test]
fn set_slot_writes_by_attnum_and_rejects_out_of_range() -> Result<()> {
    let mut row = vec![Datum::Null, Datum::Null];
    set_slot(&mut row, 2, Datum::Int4(7))?;
    assert_eq!(row[1], Datum::Int4(7));
    assert_eq!(row[0], Datum::Null);
    assert!(set_slot(&mut row, 3, Datum::Int4(1)).is_err());
    assert!(set_slot(&mut row, 0, Datum::Int4(1)).is_err());
    Ok(())
}
