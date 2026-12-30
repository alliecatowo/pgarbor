use super::*;
use super::write::encode_plain_row_to_buf;
use crate::row_size::tuple_len;
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_common::{KvRead, KvWrite};
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use crate::tabledesc::ColDesc;
use pgarbor_catalog::model::RelKind;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;
use std::cell::Cell;

const RELID: Oid = 16400;

fn col(attnum: i16, name: &str, dropped: bool, missing: Option<Datum>) -> ColDesc {
    ColDesc {
        attnum,
        name: name.to_string(),
        ty: TypeId::of(23),
        not_null: false,
        dropped,
        generated: None,
        identity: None,
        missing,
        storage: None,
        compression: None,
        collation: 0,
    }
}

fn table(cols: Vec<ColDesc>) -> TableDesc {
    TableDesc {
        oid: RELID,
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

/// Three live int4 columns.
fn simple_table() -> TableDesc {
    table(vec![col(1, "a", false, None), col(2, "b", false, None), col(3, "c", false, None)])
}

/// Run `f` with an executor over `txn` (catalog env from the bootstrapped in-memory store).
fn with_ex<T>(txn: &mut MemTxn, f: impl FnOnce(&mut Executor<'_, '_, '_>) -> T) -> T {
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn row3(i: i32) -> Vec<Datum> {
    vec![Datum::Int4(i), Datum::text(format!("v{i}")), Datum::Null]
}

#[test]
fn encode_decode_roundtrip() {
    let td = simple_table();
    let row = row3(7);
    let bytes = encode_row(&td, &row).unwrap();
    assert_eq!(decode_row(&td, &bytes, None).unwrap(), row);
    assert_eq!(decode_row(&td, &bytes, Some(&[true, true, true])).unwrap(), row);
    assert_eq!(decode_row(&td, &bytes, Some(&[false, true, false])).unwrap(), vec![Datum::Null, Datum::text("v7"), Datum::Null]);
}

#[test]
fn encode_rejects_wrong_width_and_dropped_values() {
    let td = simple_table();
    assert!(encode_row(&td, &[Datum::Int4(1)]).is_err());
    let td2 = table(vec![col(1, "a", false, None), col(2, "b", true, None)]);
    assert!(encode_row(&td2, &[Datum::Int4(1), Datum::Int4(5)]).is_err());
    assert!(encode_row(&td2, &[Datum::Int4(1), Datum::Null]).is_ok());
}

#[test]
fn short_row_is_completed_with_missing_value() {
    let td = table(vec![
        col(1, "a", false, None),
        col(2, "b", true, None),
        col(3, "c", false, Some(Datum::Int4(9))),
    ]);
    // Written before `c` existed: one stored value, and the dropped slot 2 is not present.
    let stored = tuple::encode_row(&[Datum::Int4(1)]).unwrap();
    let expect = vec![Datum::Int4(1), Datum::Null, Datum::Int4(9)];
    assert_eq!(decode_row(&td, &stored, None).unwrap(), expect);
    assert_eq!(decode_row(&td, &stored, Some(&[true, true, true])).unwrap(), expect);
    assert_eq!(decode_row(&td, &stored, Some(&[true, false, true])).unwrap(), vec![Datum::Int4(1), Datum::Null, Datum::Int4(9)]);
    assert_eq!(decode_row(&td, &stored, Some(&[false, false, false])).unwrap(), vec![Datum::Null, Datum::Null, Datum::Null]);
    // A stored NULL is not replaced by the missing value.
    let stored_null = tuple::encode_row(&[Datum::Int4(1), Datum::Null, Datum::Null]).unwrap();
    assert_eq!(decode_row(&td, &stored_null, None).unwrap(), vec![Datum::Int4(1), Datum::Null, Datum::Null]);
}

#[test]
fn insert_get_and_write_rows() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    with_ex(&mut txn, |ex| {
        assert_eq!(insert_heap(ex, &td, &row3(1)).unwrap(), 1);
        assert_eq!(insert_heap(ex, &td, &row3(2)).unwrap(), 2);
        assert_eq!(insert_heap(ex, &td, &row3(3)).unwrap(), 3);
        assert_eq!(get_row(ex, &td, 2).unwrap(), Some(row3(2)));
        assert_eq!(get_row(ex, &td, 99).unwrap(), None);
        write_row(ex, &td, 2, &row3(20)).unwrap();
        assert_eq!(get_row(ex, &td, 2).unwrap(), Some(row3(20)));
    });
}

#[test]
fn cursor_scans_in_rowid_order_across_batches() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    let rows: Vec<Vec<Datum>> = (0..600).map(row3).collect();
    let out = with_ex(&mut txn, |ex| {
        let ids = insert_heap_batch(ex, &td, &rows).unwrap();
        assert_eq!(ids, (1..=600u64).collect::<Vec<u64>>());
        let mut cur = HeapCursor::new(RELID);
        let mut out: Vec<(u64, Vec<Datum>)> = Vec::new();
        while let Some(item) = cur.next(ex, &td, None).unwrap() {
            out.push(item);
        }
        // Exhausted cursors keep returning None.
        assert!(cur.next(ex, &td, None).unwrap().is_none());
        out
    });
    assert_eq!(out.len(), 600);
    for (i, (rowid, row)) in out.iter().enumerate() {
        assert_eq!(*rowid, i as u64 + 1);
        assert_eq!(row, &row3(i as i32));
    }
}

/// Row ids in the order of a scan.
fn scan(ex: &mut Executor, td: &TableDesc) -> Vec<u64> {
    let mut cur = HeapCursor::new(td.oid);
    std::iter::from_fn(|| cur.next(ex, td, None).unwrap()).map(|(rowid, _)| rowid).collect()
}

#[test]
fn updated_rows_are_scanned_after_the_others() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    with_ex(&mut txn, |ex| {
        insert_heap_batch(ex, &td, &(1..=4).map(row3).collect::<Vec<_>>()).unwrap();
        write_row(ex, &td, 2, &row3(20)).unwrap();
        assert_eq!(scan(ex, &td), [1, 3, 4, 2]);
        write_row(ex, &td, 1, &row3(10)).unwrap();
        assert_eq!(insert_heap(ex, &td, &row3(5)).unwrap(), 5);
        assert_eq!(scan(ex, &td), [3, 4, 2, 1, 5]);
        // The place a row left does not count.
        write_row(ex, &td, 2, &row3(21)).unwrap();
        assert_eq!(scan(ex, &td), [3, 4, 1, 5, 2]);
        delete_heap(ex, RELID, 1).unwrap();
        assert_eq!(scan(ex, &td), [3, 4, 5, 2]);
        let mut cur = HeapCursor::by_rowid(RELID);
        assert_eq!(cur.next(ex, &td, None).unwrap(), Some((2, row3(21))));
        // A new storage keeps the order, and rows written later still come last.
        renumber_rows(ex, RELID, Some(&td)).unwrap();
        assert_eq!(scan(ex, &td), [3, 4, 5, 2]);
        assert_eq!(insert_heap(ex, &td, &row3(6)).unwrap(), 6);
        write_row(ex, &td, 4, &row3(40)).unwrap();
        assert_eq!(scan(ex, &td), [3, 5, 2, 6, 4]);
        delete_relation_data(ex, RELID).unwrap();
        assert_eq!(scan(ex, &td), [0u64; 0]);
        assert_eq!(insert_heap(ex, &td, &row3(7)).unwrap(), 7);
        assert_eq!(scan(ex, &td), [7]);
    });
}

#[test]
fn many_updated_rows_keep_the_order_of_their_updates() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    with_ex(&mut txn, |ex| {
        insert_heap_batch(ex, &td, &(1..=1500).map(row3).collect::<Vec<_>>()).unwrap();
        let (odd, even): (Vec<u64>, Vec<u64>) = (1..=1500).partition(|r| r % 2 == 1);
        for rowid in even.iter().chain(odd.iter().rev()) {
            write_row(ex, &td, *rowid, &row3(0)).unwrap();
        }
        assert_eq!(scan(ex, &td), even.iter().chain(odd.iter().rev()).copied().collect::<Vec<_>>());
    });
}

#[test]
fn cursor_reset_restarts_scan() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    with_ex(&mut txn, |ex| {
        insert_heap(ex, &td, &row3(1)).unwrap();
        insert_heap(ex, &td, &row3(2)).unwrap();
        let mut cur = HeapCursor::new(RELID);
        assert_eq!(cur.next(ex, &td, None).unwrap().map(|r| r.0), Some(1));
        cur.reset();
        assert_eq!(cur.next(ex, &td, None).unwrap().map(|r| r.0), Some(1));
        assert_eq!(cur.next(ex, &td, None).unwrap().map(|r| r.0), Some(2));
        assert!(cur.next(ex, &td, None).unwrap().is_none());
    });
}

#[test]
fn delete_relation_data_removes_only_that_prefix() {
    let mut txn = MemTxn::new();
    let val = tuple::encode_row(&[Datum::Int4(1)]).unwrap();
    for r in 1..=600u64 {
        txn.put(&row_key(RELID, r), &val).unwrap();
    }
    txn.put(&row_key(RELID - 1, 1), &val).unwrap();
    txn.put(&row_key(RELID + 1, 1), &val).unwrap();
    let deleted = with_ex(&mut txn, |ex| delete_relation_data(ex, RELID).unwrap());
    assert_eq!(deleted, 600);
    assert_eq!(txn.scan_prefix(&RELID.to_be_bytes()).unwrap().count(), 0);
    assert!(txn.get(&row_key(RELID - 1, 1)).unwrap().is_some());
    assert!(txn.get(&row_key(RELID + 1, 1)).unwrap().is_some());
}

#[test]
fn lock_row_reports_current_then_gone() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    with_ex(&mut txn, |ex| {
        let id = insert_heap(ex, &td, &row3(5)).unwrap();
        let before = lock_row(ex, &td, id, LockMode::ForUpdate, WaitPolicy::Block).unwrap();
        assert_eq!(before, RowLock::Current(row3(5)));
        assert!(delete_heap(ex, RELID, id).unwrap());
        assert!(!delete_heap(ex, RELID, id).unwrap());
        assert_eq!(lock_row(ex, &td, id, LockMode::ForUpdate, WaitPolicy::Block).unwrap(), RowLock::Gone);
    });
}

#[test]
fn heap_cursor_rejects_foreign_descriptor() {
    let mut txn = MemTxn::new();
    let td = simple_table();
    let mut other = table(vec![col(1, "a", false, None)]);
    other.oid = RELID + 1;
    with_ex(&mut txn, |ex| {
        let mut cur = HeapCursor::new(RELID);
        assert!(cur.next(ex, &other, None).is_err());
        assert!(cur.next(ex, &td, None).unwrap().is_none());
    });
}

#[test]
fn plain_buf_encoder_matches_encode_row_and_tuple_len() {
    use pgarbor_types::oids;
    let mut c_bool = col(1, "b", false, None);
    c_bool.ty = TypeId::of(oids::BOOL);
    let mut c_i2 = col(2, "s", false, None);
    c_i2.ty = TypeId::of(oids::INT2);
    let c_i4 = col(3, "i", false, None);
    let mut c_oid = col(4, "o", false, None);
    c_oid.ty = TypeId::of(oids::OID);
    let mut c_i8 = col(5, "l", false, None);
    c_i8.ty = TypeId::of(oids::INT8);
    let mut c_txt = col(6, "t", false, None);
    c_txt.ty = TypeId::of(oids::TEXT);
    let c_drop = col(7, "gone", true, None);
    let td = table(vec![c_bool, c_i2, c_i4, c_oid, c_i8, c_txt, c_drop]);
    let row = vec![
        Datum::Bool(true),
        Datum::Int2(-12),
        Datum::Int4(42),
        Datum::Oid(99),
        Datum::Int8(1234567890123),
        Datum::text("payload-00000001"),
        Datum::Null,
    ];
    let mut txn = MemTxn::new();
    with_ex(&mut txn, |ex| {
        let mut buf = Vec::new();
        let size = encode_plain_row_to_buf(&td, &row, &mut buf).expect("plain row");
        assert_eq!(buf.as_slice(), encode_row(&td, &row).unwrap().as_slice());
        assert_eq!(size, tuple_len(ex, &td, &row).unwrap());

        // Wrong width, non-null dropped slot, and long text must fall back cleanly.
        buf.clear();
        assert!(encode_plain_row_to_buf(&td, &row[..3], &mut buf).is_none());
        assert!(buf.is_empty());
        let mut bad_drop = row.clone();
        bad_drop[6] = Datum::Int4(1);
        assert!(encode_plain_row_to_buf(&td, &bad_drop, &mut buf).is_none());
        assert!(buf.is_empty());
        let mut long_txt = row.clone();
        long_txt[5] = Datum::Text("x".repeat(127));
        assert!(encode_plain_row_to_buf(&td, &long_txt, &mut buf).is_none());
        assert!(buf.is_empty());
    });
}
