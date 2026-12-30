use std::cell::Cell;
use std::ops::Bound;

use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_common::{Oid, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::encode::{assemble_rows_with_seqs, build_slot_sources, try_encode_plain_vals, BulkDefault, BulkSources};
use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::row_size;
use crate::runtime::Runtime;
use crate::tabledesc::ColDesc;

fn col(attnum: i16, name: &str, dropped: bool) -> ColDesc {
    ColDesc {
        attnum,
        name: name.to_string(),
        ty: TypeId::INT4,
        not_null: false,
        dropped,
        generated: None,
        identity: None,
        missing: None,
        storage: None,
        compression: None,
        collation: 0,
    }
}

fn table(cols: Vec<ColDesc>) -> TableDesc {
    TableDesc {
        oid: 16400,
        schema: "public".to_string(),
        name: "t".to_string(),
        kind: RelKind::Table,
        cols,
        indexes: Vec::new(),
        unfinished: Vec::new(),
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

/// Runs `f` with a live executor over an empty in-memory transaction and bootstrapped catalog.
fn with_executor<T>(f: impl FnOnce(&mut Executor<'_, '_, '_>) -> T) -> T {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let mut txn = MemTxn::new();
    let cell = Cell::new(1u128);
    let guc = NoGuc;
    let services = NoServices;
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

#[test]
fn assemble_places_supplied_values_and_nulls_dropped_slots() {
    let td = table(vec![col(1, "a", false), col(2, "gone", true), col(3, "c", false)]);
    let spec = InsertSpec { columns: vec![1, 3], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };
    let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(1), Datum::Int4(3)]));
    assert_eq!(out.unwrap(), vec![Datum::Int4(1), Datum::Null, Datum::Int4(3)]);
}

#[test]
fn assemble_rejects_value_count_mismatch() {
    let td = table(vec![col(1, "a", false), col(2, "b", false)]);
    let spec = InsertSpec { columns: vec![1, 2], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };
    let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(1)]));
    assert!(out.is_err());
}

#[test]
fn assemble_rejects_attnum_outside_relation() {
    let td = table(vec![col(1, "a", false)]);
    let spec = InsertSpec { columns: vec![9], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };
    let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(1)]));
    assert!(out.is_err());
}

#[test]
fn defaults_fill_unsupplied_columns_and_generated_sees_full_row() {
    let td = table(vec![col(1, "a", false), col(2, "b", false), col(3, "c", false)]);
    let spec = InsertSpec {
        columns: vec![1],
        defaults: vec![(2, BoundExpr::constant(Datum::Int4(7), TypeId::INT4))],
        supplied_checks: Vec::new(),
        generated: vec![(3, BoundExpr::input_ref(1, TypeId::INT4))],
        on_conflict: None,
    };
    let out = with_executor(|ex| assemble_row(ex, &td, &spec, &[Datum::Int4(5)]));
    assert_eq!(out.unwrap(), vec![Datum::Int4(5), Datum::Int4(7), Datum::Int4(7)]);
}

#[test]
fn insert_row_rejects_null_in_not_null_column() {
    let mut c = col(1, "a", false);
    c.not_null = true;
    let td = table(vec![c]);
    let out = with_executor(|ex| insert_row(ex, &td, vec![Datum::Null]));
    assert!(out.is_err());
}

#[test]
fn plain_vals_encoder_matches_encode_row_and_tuple_len() {
    let mut text_col = col(2, "b", false);
    text_col.ty = TypeId::TEXT;
    let mut oid_col = col(3, "c", false);
    oid_col.ty = TypeId::OID;
    let td = table(vec![col(1, "a", false), text_col, oid_col]);
    let defaults = vec![BulkDefault::Const(2, Datum::Oid(42))];
    let seq_batches = vec![(0usize, TypeId::INT4, vec![10i64, 11i64])];
    let inputs = vec![vec![Datum::Text("hi".into())], vec![Datum::Null]];
    let sources = build_slot_sources(&td, &[1], &defaults, &seq_batches);
    let mut hdr = Vec::new();
    RowHeader::new(7, 1, 1).encode_with(1, &[], &mut hdr);
    with_executor(|ex| {
        let bulk = BulkSources { sources: &sources, defaults: &defaults, seq_batches: &seq_batches };
        let (sizes, offsets, vals) =
            try_encode_plain_vals(ex, &td, &bulk, &inputs, &hdr, 1)
                .unwrap()
                .expect("plain vals should apply");
        let assembled = assemble_rows_with_seqs(&td, &[1], &defaults, &seq_batches, inputs).unwrap();
        for (i, row) in assembled.iter().enumerate() {
            let got_entry = &vals[offsets[i] as usize..offsets[i + 1] as usize];
            assert_eq!(&got_entry[..hdr.len()], hdr.as_slice());
            assert_eq!(&got_entry[hdr.len()..], rowstore::encode_row(&td, row).unwrap().as_slice());
            assert_eq!(sizes[i], row_size::tuple_len(ex, &td, row).unwrap());
        }
    });
}

#[test]
fn can_bulk_insert_uses_txn_can_bulk_insert_not_can_bulk_write() {
    struct BulkFlagTxn {
        inner: MemTxn,
        allow_write: bool,
        allow_insert: bool,
    }
    impl pgarbor_common::KvRead for BulkFlagTxn {
        fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> { self.inner.get(key) }
        fn scan<'a>(&'a self, l: Bound<&[u8]>, u: Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> { self.inner.scan(l, u) }
        fn scan_rev<'a>(&'a self, l: Bound<&[u8]>, u: Bound<&[u8]>) -> Result<pgarbor_common::KvIter<'a>> { self.inner.scan_rev(l, u) }
    }
    impl pgarbor_common::KvWrite for BulkFlagTxn {
        fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> { self.inner.put(key, value) }
        fn delete(&mut self, key: &[u8]) -> Result<bool> { self.inner.delete(key) }
    }
    impl crate::txn::ExecTxn for BulkFlagTxn {
        fn txn_id(&self) -> u64 { self.inner.txn_id() }
        fn isolation(&self) -> pgarbor_core::IsolationLevel { self.inner.isolation() }
        fn is_read_only(&self) -> bool { self.inner.is_read_only() }
        fn check_interrupts(&self) -> Result<()> { self.inner.check_interrupts() }
        fn check_writable(&self, cmd: &str) -> Result<()> { self.inner.check_writable(cmd) }
        fn alloc_rowids(&mut self, relid: pgarbor_common::RelId, n: u64) -> Result<std::ops::Range<u64>> { self.inner.alloc_rowids(relid, n) }
        fn alloc_slots(&mut self, relid: pgarbor_common::RelId, n: u64) -> Result<std::ops::Range<u64>> { self.inner.alloc_slots(relid, n) }
        fn put_fresh(&mut self, key: &[u8], value: &[u8]) -> Result<()> { self.inner.put_fresh(key, value) }
        fn lock_current(&mut self, key: &[u8], mode: LockMode, policy: WaitPolicy) -> Result<crate::txn::LatestRead> { self.inner.lock_current(key, mode, policy) }
        fn pending_list(&mut self, index: Oid, change: &mut dyn FnMut(&mut pgarbor_core::PendingList)) { self.inner.pending_list(index, change) }
        fn lock_relation(&mut self, relid: pgarbor_common::RelId, mode: LockMode, policy: WaitPolicy) -> Result<bool> { self.inner.lock_relation(relid, mode, policy) }
        fn unlock_relation(&mut self, relid: pgarbor_common::RelId, mode: LockMode) -> Result<()> { self.inner.unlock_relation(relid, mode) }
        fn lock_relation_session(&mut self, relid: pgarbor_common::RelId, mode: LockMode) -> Result<()> { self.inner.lock_relation_session(relid, mode) }
        fn unlock_relation_session(&mut self, relid: pgarbor_common::RelId, mode: LockMode) -> Result<()> { self.inner.unlock_relation_session(relid, mode) }
        fn lock_ddl(&mut self) -> Result<()> { self.inner.lock_ddl() }
        fn try_lock_ddl(&mut self, shared: bool) -> Result<bool> { self.inner.try_lock_ddl(shared) }
        fn lock_shared_ddl(&mut self) -> Result<()> { self.inner.lock_shared_ddl() }
        fn create_database(&mut self, oid: Oid, source: pgarbor_core::txn::DatabaseSource) -> Result<()> { self.inner.create_database(oid, source) }
        fn drop_database(&mut self, oid: Oid, name: &str, force: bool) -> Result<()> { self.inner.drop_database(oid, name, force) }
        fn other_database_session_roles(&self, oid: Oid) -> Vec<Oid> { self.inner.other_database_session_roles(oid) }
        fn ensure_rewrite_snapshot(&mut self, tables: &[pgarbor_common::RelId]) -> Result<()> { self.inner.ensure_rewrite_snapshot(tables) }
        fn require_unused_database(&self, oid: Oid, name: &str) -> Result<()> { self.inner.require_unused_database(oid, name) }
        fn committed_database(&self, oid: Oid) -> Result<Option<Box<dyn pgarbor_common::KvRead>>> { self.inner.committed_database(oid) }
        fn advisory_lock(&mut self, k: pgarbor_core::locks::AdvisoryKey, m: pgarbor_core::locks::AdvisoryMode, s: pgarbor_core::locks::AdvisoryScope, w: bool) -> Result<bool> { self.inner.advisory_lock(k, m, s, w) }
        fn advisory_unlock(&mut self, k: pgarbor_core::locks::AdvisoryKey, m: pgarbor_core::locks::AdvisoryMode) -> Result<pgarbor_core::locks::UnlockResult> { self.inner.advisory_unlock(k, m) }
        fn advisory_unlock_all(&mut self) -> Result<()> { self.inner.advisory_unlock_all() }
        fn alloc_oid(&mut self, seed: &dyn Fn(&dyn pgarbor_common::KvRead) -> Result<Oid>) -> Result<Oid> { self.inner.alloc_oid(seed) }
        fn next_attribute_version(&mut self, above: u64) -> Result<u64> { self.inner.next_attribute_version(above) }
        fn seq_nextval(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams) -> Result<i64> { self.inner.seq_nextval(r, p) }
        fn seq_setval(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams, v: i64, c: bool) -> Result<i64> { self.inner.seq_setval(r, p, v, c) }
        fn seq_currval(&self, r: pgarbor_common::RelId, n: &str) -> Result<i64> { self.inner.seq_currval(r, n) }
        fn seq_lastval(&self) -> Result<(pgarbor_common::RelId, i64)> { self.inner.seq_lastval() }
        fn seq_state(&self, r: pgarbor_common::RelId) -> Result<pgarbor_core::sequence::SequenceState> { self.inner.seq_state(r) }
        fn seq_create(&mut self, r: pgarbor_common::RelId, p: &pgarbor_core::sequence::SequenceParams) -> Result<()> { self.inner.seq_create(r, p) }
        fn seq_restart(&mut self, r: pgarbor_common::RelId, v: i64) -> Result<()> { self.inner.seq_restart(r, v) }
        fn seq_drop(&mut self, r: pgarbor_common::RelId) -> Result<()> { self.inner.seq_drop(r) }
        fn can_bulk_write(&mut self) -> bool { self.allow_write }
        fn can_bulk_insert(&mut self) -> bool { self.allow_insert }
    }

    let (mut kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
    let rel_spec = pgarbor_catalog::ddl::spec::CreateTableSpec {
        namespace: 2200,
        name: "bulk_flag_t".into(),
        owner: 10,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![pgarbor_catalog::ddl::spec::ColumnSpec::new("a", TypeId::INT4)],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| t.create_table(&rel_spec).map(|_| ())).unwrap();
    let oid = env.snapshot().user_relations().find(|r| r.name == "bulk_flag_t").unwrap().oid;
    let td = table(vec![col(1, "a", false)]);
    let td = TableDesc { oid, ..td };
    let spec = InsertSpec { columns: vec![1], defaults: Vec::new(), supplied_checks: Vec::new(), generated: Vec::new(), on_conflict: None };

    let check = |allow_write, allow_insert| -> bool {
        let mut txn = BulkFlagTxn { inner: MemTxn::new(), allow_write, allow_insert };
        let cell = Cell::new(1u128);
        let guc = NoGuc;
        let services = NoServices;
        let se = SessionEnv::new(env.clone(), IoConfig::default(), &guc, &services, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        can_bulk_insert(&mut ex, &td, &spec, true, true, true).unwrap()
    };
    assert!(check(false, true), "can_bulk_insert must allow bulk insert when only attempt logging disables can_bulk_write");
    assert!(!check(true, false), "can_bulk_insert must deny bulk insert when txn.can_bulk_insert() is false");
}

#[test]
fn int4_text_vals_encoder_matches_encode_row_and_tuple_len() {
    let mut text_col = col(2, "val", false);
    text_col.ty = TypeId::TEXT;
    let td = table(vec![col(1, "id", false), text_col]);
    let inputs = vec![
        vec![Datum::Int4(1), Datum::Text("v1".into())],
        vec![Datum::Int4(2), Datum::Null],
        vec![Datum::Null, Datum::Text("hello".into())],
        vec![Datum::Null, Datum::Null],
    ];
    let sources = build_slot_sources(&td, &[0, 1], &[], &[]);
    let mut hdr = Vec::new();
    RowHeader::new(9, 1, 1).encode_with(1, &[], &mut hdr);
    with_executor(|ex| {
        let bulk = BulkSources { sources: &sources, defaults: &[], seq_batches: &[] };
        let (sizes, offsets, vals) =
            try_encode_plain_vals(ex, &td, &bulk, &inputs, &hdr, 2)
                .unwrap()
                .expect("int4+text fast encoder should apply");
        for (i, row) in inputs.iter().enumerate() {
            let got_entry = &vals[offsets[i] as usize..offsets[i + 1] as usize];
            assert_eq!(&got_entry[..hdr.len()], hdr.as_slice());
            assert_eq!(&got_entry[hdr.len()..], rowstore::encode_row(&td, row).unwrap().as_slice());
            assert_eq!(sizes[i], row_size::tuple_len(ex, &td, row).unwrap());
        }
    });
}
