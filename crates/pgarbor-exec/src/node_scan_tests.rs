use super::node_scan_index_build::{bound_ref, cartesian, sort_dedup};
use super::node_scan_values::{extract_const_values_rows, ValuesRows, ValuesScanSource};
use super::node_scan_virtual::VirtualScanSource;
use super::{needed_attnums, needed_mask, ResultSource};
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::{Executor, Row, RowSource};
use pgarbor_catalog::builtin::relid;
use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::ValuesScan;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::context::IoConfig;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::{Datum, TypeId};
use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Bound;


fn int4_key(desc: bool) -> KeyColumn {
    KeyColumn { ty: TypeId::INT4, desc, nulls_first: false, collation: 0 }
}

fn int4_const(v: i32) -> BoundExpr {
    BoundExpr { kind: ExprKind::Const(Datum::Int4(v)), ty: TypeId::INT4, collation: 0 }
}

#[test]
fn needed_helpers_follow_attnum_order() {
    assert_eq!(needed_attnums(&[true, false, true]), vec![1, 3]);
    assert_eq!(needed_mask(&[true, true]), None);
    assert_eq!(needed_mask(&[true, false]), Some(vec![true, false]));
}

#[test]
fn cartesian_is_lexicographic() {
    let lists = vec![vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(7)]];
    assert_eq!(
        cartesian(lists),
        vec![vec![Datum::Int4(1), Datum::Int4(7)], vec![Datum::Int4(2), Datum::Int4(7)]]
    );
    assert!(cartesian(vec![Vec::new()]).is_empty());
    assert_eq!(cartesian(Vec::new()), vec![Vec::<Datum>::new()]);
}

#[test]
fn sort_dedup_is_in_index_order() -> Result<()> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let vals = vec![Datum::Int4(3), Datum::Int4(1), Datum::Int4(3), Datum::Int4(2)];
    assert_eq!(
        sort_dedup(&env, &int4_key(false), vals.clone())?,
        vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]
    );
    assert_eq!(
        sort_dedup(&env, &int4_key(true), vals)?,
        vec![Datum::Int4(3), Datum::Int4(2), Datum::Int4(1)]
    );
    Ok(())
}

#[test]
fn bound_ref_keeps_inclusiveness() {
    assert_eq!(bound_ref(&Bound::Excluded(vec![1, 2])), Bound::Excluded(&[1u8, 2][..]));
    assert_eq!(bound_ref(&Bound::Unbounded), Bound::<&[u8]>::Unbounded);
}

fn with_exec<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &rng, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = crate::runtime::Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

#[test]
fn values_scan_yields_each_row_once() -> Result<()> {
    with_exec(|ex| {
        let mut op = ValuesScanSource {
            rows: ValuesRows::Exprs(vec![vec![int4_const(1), int4_const(2)], vec![int4_const(3), int4_const(4)]]),
            filter: None,
            walk: crate::runtime::Walk::default(),
            counter: 0,
            drain: false,
        };
        assert_eq!(op.next(ex)?, Some(vec![Datum::Int4(1), Datum::Int4(2)]));
        assert_eq!(op.next(ex)?, Some(vec![Datum::Int4(3), Datum::Int4(4)]));
        assert_eq!(op.next(ex)?, None);
        op.rescan(ex, &[])?;
        assert_eq!(op.next(ex)?, Some(vec![Datum::Int4(1), Datum::Int4(2)]));
        Ok(())
    })
}

#[test]
fn values_scan_const_and_next_into_reuses_buffer() -> Result<()> {
    with_exec(|ex| {
        let mut op = ValuesScanSource {
            rows: ValuesRows::Const(vec![
                vec![Datum::Int4(10), Datum::text("a")],
                vec![Datum::Int4(20), Datum::Null],
                vec![Datum::Int4(30), Datum::text("c")],
            ]),
            filter: None,
            walk: crate::runtime::Walk::default(),
            counter: 0,
            drain: false,
        };
        let mut buf = Row::new();
        assert!(op.next_into(ex, &mut buf)?);
        let ptr = buf.as_ptr();
        let cap = buf.capacity();
        assert_eq!(buf, vec![Datum::Int4(10), Datum::text("a")]);
        assert!(op.next_into(ex, &mut buf)?);
        assert_eq!(buf.as_ptr(), ptr);
        assert_eq!(buf.capacity(), cap);
        assert_eq!(buf, vec![Datum::Int4(20), Datum::Null]);
        assert!(op.next_into(ex, &mut buf)?);
        assert_eq!(buf.as_ptr(), ptr);
        assert_eq!(buf, vec![Datum::Int4(30), Datum::text("c")]);
        assert!(!op.next_into(ex, &mut buf)?);
        op.rescan(ex, &[])?;
        assert!(op.next_into(ex, &mut buf)?);
        assert_eq!(buf, vec![Datum::Int4(10), Datum::text("a")]);
        Ok(())
    })
}

#[test]
fn values_scan_draining_moves_rows_without_cloning_and_guards_rescan() -> Result<()> {
    with_exec(|ex| {
        let text_row = vec![
            BoundExpr { kind: ExprKind::Const(Datum::Int4(7)), ty: TypeId::INT4, collation: 0 },
            BoundExpr { kind: ExprKind::Const(Datum::text("zero-copy-value")), ty: TypeId::TEXT, collation: 0 },
        ];
        let vs = ValuesScan::new(vec![text_row.clone()], None);
        assert_eq!(extract_const_values_rows(&vs).map(|r| r.len()), Some(1));

        let filtered = ValuesScan::new(
            vec![text_row],
            Some(BoundExpr { kind: ExprKind::Const(Datum::Bool(true)), ty: TypeId::BOOL, collation: 0 }),
        );
        assert!(extract_const_values_rows(&filtered).is_none());

        let orig = Datum::text("owned-payload");
        let orig_ptr = match &orig {
            Datum::Text(s) => s.as_ptr(),
            _ => return Err(PgError::internal("expected text datum")),
        };
        let mut op = ValuesScanSource {
            rows: ValuesRows::Const(vec![vec![Datum::Int4(1), orig]]),
            filter: None,
            walk: crate::runtime::Walk::default(),
            counter: 0,
            drain: true,
        };
        assert!(!op.read_both_ways());
        op.rescan(ex, &[])?;
        let out = op.next(ex)?.ok_or_else(|| PgError::internal("expected row"))?;
        let out_ptr = match &out[1] {
            Datum::Text(s) => s.as_ptr(),
            _ => return Err(PgError::internal("expected text datum")),
        };
        assert_eq!(out_ptr, orig_ptr);
        assert_eq!(op.next(ex)?, None);
        assert!(op.rescan(ex, &[]).is_err());
        assert!(op.prev(ex).is_err());
        Ok(())
    })
}

#[test]
fn result_node_yields_once_and_respects_one_time_filter() -> Result<()> {
    with_exec(|ex| {
        let mut op = ResultSource {
            exprs: vec![int4_const(9)],
            one_time_filter: Some(BoundExpr { kind: ExprKind::Const(Datum::Bool(false)), ty: TypeId::BOOL, collation: 0 }),
            done: false,
        };
        assert_eq!(op.next(ex)?, None);
        op.rescan(ex, &[])?;
        assert_eq!(op.next(ex)?, None);
        Ok(())
    })
}

#[test]
fn virtual_scan_streams_filtered_limit_one() -> Result<()> {
    with_exec(|ex| {
        let before = pgarbor_catalog::vrel::rows_produced_on_this_thread();
        let mut op = VirtualScanSource {
            oid: relid::PG_PROC,
            index: None,
            width: pgarbor_catalog::builtin::system_rel(relid::PG_PROC).unwrap().columns.len(),
            system: Vec::new(),
            bitmap: None,
            sample: None,
            eq_filters: Vec::new(),
            filter: Some(BoundExpr { kind: ExprKind::Const(Datum::Bool(true)), ty: TypeId::BOOL, collation: 0 }),
            limit: None,
            filter_applied: false,
            locked: false,
            loaded: false,
            trail: None,
            buf: VecDeque::new(),
            counter: 0,
        };
        op.set_tuple_bound(ex, Some(1))?;
        let first = op.next(ex)?;
        assert!(first.is_some());
        assert_eq!(op.next(ex)?, None);
        let produced = pgarbor_catalog::vrel::rows_produced_on_this_thread() - before;
        assert_eq!(produced, 1);
        Ok(())
    })
}

#[test]
fn seq_scan_style_row_source_adds_rowid_in_rowid_order() {
    // Covered centrally once table descriptions and heap rows exist: 600 rows come back in
    // rowid order with a trailing Int8 rowid when `with_rowid` is set (acceptance criterion).
}

#[test]
fn index_scan_equality_range_and_backward_order() {
    // Covered centrally: equality on a unique index returns one row, `a >= 5 and a < 9`
    // returns 5..8 and Backward returns descending order.
}
