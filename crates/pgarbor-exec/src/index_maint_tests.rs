use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use crate::tabledesc::{ColDesc, IdxKeyDesc};
use pgarbor_catalog::model::{IndexMethod, RelKind};
use pgarbor_types::context::IoConfig;
use pgarbor_common::SqlState;
use pgarbor_types::keycodec::KeyColumn;
use crate::txn::kv_scan_vec;
use std::cell::Cell;

/// Table 16400 with one column `a int4` and a unique index 16401 on it.
fn test_table() -> TableDesc {
    TableDesc {
        oid: 16400,
        schema: "public".into(),
        name: "t".into(),
        kind: RelKind::Table,
        cols: vec![ColDesc {
            attnum: 1,
            name: "a".into(),
            ty: TypeId::INT4,
            not_null: false,
            dropped: false,
            generated: None,
            identity: None,
            missing: None,
            storage: None,
        compression: None,
        collation: 0,
        }],
        unfinished: Vec::new(),
        indexes: vec![IndexDesc {
            valid: true,
            stale: None,
            oid: 16401,
            name: "t_a_key".into(),
            unique: true,
            primary: false,
            deferrable: false,
            nulls_not_distinct: false,
            include: Vec::new(),
            keys: vec![IdxKeyDesc {
                column: Some(1),
                expr: None,
                ty: TypeId::INT4,
                descending: false,
                nulls_first: false,
                label: "a".into(),
            }],
            key_cols: vec![KeyColumn::asc(TypeId::INT4)],
            predicate: None,
            constraint: None,
            method: IndexMethod::Btree,
            exclusion: Vec::new(),
            without_overlaps: false,
            checks: Vec::new(),
            rules: vec![pgarbor_catalog::index_am::KeyRule::Ordered],
            key_options: Vec::new(),
            returned: Vec::new(),
            support: vec![None],
            options: Vec::new(),
        }],
        checks: Vec::new(),
        virtual_not_null: Vec::new(),
        stored_generated: Vec::new(),
        renamed_labels: None,
        toast_target: None,
        fill_reserve: 0,
        fks_out: Vec::new(),
        fks_in: Vec::new(),
    }
}

/// Runs `body` with an executor over `txn` (a MemTxn with the bootstrapped catalog).
fn run_with_ex(txn: &mut MemTxn, body: &mut dyn FnMut(&mut Executor<'_, '_, '_>) -> Result<()>) -> Result<()> {
    let (_, catalog) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(catalog, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    body(&mut ex)
}

fn all_keys(ex: &mut Executor) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    kv_scan_vec(&*ex.txn(), Bound::Unbounded, Bound::Unbounded, usize::MAX)
}

#[test]
fn duplicate_key_insert_is_23505() -> Result<()> {
    let td = test_table();
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        insert_entries(ex, &td, 1, &[Datum::Int4(1)])?;
        let err = match insert_entries(ex, &td, 2, &[Datum::Int4(1)]) {
            Err(e) => e,
            Ok(_) => return Err(PgError::internal("duplicate insert was accepted")),
        };
        assert_eq!(err.sqlstate.code(), "23505");
        assert_eq!(err.message, "duplicate key value violates unique constraint \"t_a_key\"");
        assert_eq!(err.detail.as_deref(), Some("Key (a)=(1) already exists."));
        Ok(())
    })
}

#[test]
fn null_keys_do_not_conflict() -> Result<()> {
    let td = test_table();
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        insert_entries(ex, &td, 1, &[Datum::Null])?;
        insert_entries(ex, &td, 2, &[Datum::Null])?;
        assert_eq!(all_keys(ex)?.len(), 2);
        Ok(())
    })
}

#[test]
fn update_with_unchanged_key_writes_nothing() -> Result<()> {
    let td = test_table();
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        insert_entries(ex, &td, 1, &[Datum::Int4(5)])?;
        let before = all_keys(ex)?;
        update_entries(ex, &td, 1, &[Datum::Int4(5)], &[Datum::Int4(5)], None)?;
        assert_eq!(all_keys(ex)?, before);
        Ok(())
    })
}

#[test]
fn update_that_changes_key_moves_entry() -> Result<()> {
    let td = test_table();
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        insert_entries(ex, &td, 1, &[Datum::Int4(5)])?;
        update_entries(ex, &td, 1, &[Datum::Int4(5)], &[Datum::Int4(6)], Some(&[1i16][..]))?;
        // The old key is free again, the new key is taken.
        insert_entries(ex, &td, 2, &[Datum::Int4(5)])?;
        assert!(insert_entries(ex, &td, 3, &[Datum::Int4(6)]).is_err());
        Ok(())
    })
}

#[test]
fn delete_removes_entry() -> Result<()> {
    let td = test_table();
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        insert_entries(ex, &td, 1, &[Datum::Int4(7)])?;
        delete_entries(ex, &td, 1, &[Datum::Int4(7)])?;
        assert!(all_keys(ex)?.is_empty());
        Ok(())
    })
}

#[test]
fn find_conflict_returns_live_row() -> Result<()> {
    let td = test_table();
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        let rowid = rowstore::insert_heap(ex, &td, &[Datum::Int4(9)])?;
        insert_entries(ex, &td, rowid, &[Datum::Int4(9)])?;
        let found = find_conflict(ex, &td, &[Datum::Int4(9)], None, Some(LockMode::ForUpdate))?;
        let found = found.ok_or_else(|| PgError::internal("expected a conflicting row"))?;
        assert_eq!(found.rowid, rowid);
        assert_eq!(found.row, vec![Datum::Int4(9)]);
        assert!(find_conflict(ex, &td, &[Datum::Int4(10)], None, Some(LockMode::ForUpdate))?.is_none());
        Ok(())
    })
}

#[test]
fn find_conflict_reports_a_non_arbiter_conflict_while_it_arbitrates_exclusion() -> Result<()> {
    // The arbiter is an exclusion constraint on `a`, so the insert must not run unprotected.
    let mut td = test_table();
    let mut arbiter = td.indexes[0].clone();
    arbiter.oid = 16402;
    arbiter.name = "arb".into();
    arbiter.unique = false;
    // int4eq; with no row in the heap it is never called.
    arbiter.exclusion = vec![pgarbor_sql::ir::OpRef { op: 96, proc: 65, name: "=".into(), volatility: pgarbor_types::catalog_data::Volatility::Immutable, strict: true, collation: 0 }];
    td.indexes.push(arbiter);
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        let key = index_key::make_entry(ex, &td.indexes[0], 1, &[Datum::Int4(9)])?
            .ok_or_else(|| PgError::internal("expected an entry"))?;
        ex.txn().put(&key.key, &index_key::entry_value(1))?;
        // No row is in the heap, so the arbiter is clear; `t_a_key` holds the key.
        let found = find_conflict(ex, &td, &[Datum::Int4(9)], Some(&[16402]), Some(LockMode::ForUpdate));
        assert_eq!(found.err().map(|e| e.sqlstate), Some(SqlState::UNIQUE_VIOLATION));
        Ok(())
    })
}

#[test]
fn deferred_unique_recheck_after_same_txn_owner_delete() -> Result<()> {
    let mut td = test_table();
    td.indexes[0].deferrable = true;
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        // Row 1 owns key 1 (unsuffixed entry).
        assert!(insert_entries(ex, &td, 1, &[Datum::Int4(1)])?.is_empty());
        // Row 2 conflicts with row 1 and is stored under a suffixed entry awaiting recheck.
        assert_eq!(insert_entries(ex, &td, 2, &[Datum::Int4(1)])?, vec![16401]);
        // Deleting the previous owner frees the unsuffixed key in the same transaction.
        delete_entries(ex, &td, 1, &[Datum::Int4(1)])?;
        // Recheck promotes row 2 from its suffixed entry to the unsuffixed owner.
        recheck(ex, &td, &td.indexes[0], 2, &[Datum::Int4(1)])?;
        let entries = all_keys(ex)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(index_key::rowid_of_entry_value(&entries[0].1)?, 2);
        // A third row inserted with the same key sees row 2 as owner and fails recheck with 23505.
        assert_eq!(insert_entries(ex, &td, 3, &[Datum::Int4(1)])?, vec![16401]);
        let err = recheck(ex, &td, &td.indexes[0], 3, &[Datum::Int4(1)]).expect_err("row 2 still owns key 1");
        assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);
        Ok(())
    })
}

#[test]
fn deferred_unique_recheck_suffixed_holder_ignores_own_and_detects_other() -> Result<()> {
    let mut td = test_table();
    td.indexes[0].deferrable = true;
    let mut txn = MemTxn::new();
    run_with_ex(&mut txn, &mut |ex: &mut Executor<'_, '_, '_>| {
        let e1 = index_key::make_entry(ex, &td.indexes[0], 1, &[Datum::Int4(7)])?
            .ok_or_else(|| PgError::internal("expected entry"))?;
        let probe = e1.probe.clone().ok_or_else(|| PgError::internal("expected probe"))?;
        let v2 = index_key::entry_value(2);
        let v3 = index_key::entry_value(3);
        // Simulate row 1 (previous owner) already deleted while rows 2 and 3 hold suffixed entries.
        ex.txn().put(&index_key::with_rowid(&probe, 2), &v2)?;
        ex.txn().put(&index_key::with_rowid(&probe, 3), &v3)?;
        // Mark the key column with a user-defined OID so `can_hold_equal_keys` / `suffixed_holder` run.
        td.indexes[0].key_cols[0].ty = TypeId { oid: FIRST_NORMAL_OID, typmod: -1 };
        assert_eq!(suffixed_holder(ex, &td.indexes[0], &probe, Some(2))?, Some(3));
        assert_eq!(suffixed_holder(ex, &td.indexes[0], &probe, Some(3))?, Some(2));
        // Once row 3 is deleted, `suffixed_holder` ignores row 2's own entry and reports free.
        ex.txn().delete(&index_key::with_rowid(&probe, 3))?;
        assert_eq!(suffixed_holder(ex, &td.indexes[0], &probe, Some(2))?, None);
        assert!(matches!(lock_key_for(ex, &td, &td.indexes[0], &probe, 2)?, KeyState::Free));
        Ok(())
    })
}
