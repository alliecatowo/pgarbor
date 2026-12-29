use std::cell::Cell;
use std::rc::Rc;

use pgarbor_sql::ir::ExprKind;
use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

/// Test source over a Vec of rows; counts pulls and rescans through shared cells.
struct VecSource {
    rows: Vec<Row>,
    pos: usize,
    pulls: Rc<Cell<usize>>,
    rescans: Rc<Cell<usize>>,
}

impl VecSource {
    fn boxed(rows: Vec<Row>, pulls: &Rc<Cell<usize>>, rescans: &Rc<Cell<usize>>) -> Box<dyn RowSource> {
        Box::new(VecSource { rows, pos: 0, pulls: Rc::clone(pulls), rescans: Rc::clone(rescans) })
    }
}

impl RowSource for VecSource {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        self.pulls.set(self.pulls.get() + 1);
        if self.pos < self.rows.len() {
            let r = self.rows[self.pos].clone();
            self.pos += 1;
            Ok(Some(r))
        } else {
            Ok(None)
        }
    }

    fn next_into(&mut self, _ex: &mut Executor, out: &mut Row) -> Result<bool> {
        self.pulls.set(self.pulls.get() + 1);
        if let Some(r) = self.rows.get(self.pos) {
            self.pos += 1;
            out.clear();
            out.extend(r.iter().cloned());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.rescans.set(self.rescans.get() + 1);
        self.pos = 0;
        Ok(())
    }
}

fn int_row(v: i32) -> Row {
    vec![Datum::Int4(v)]
}

/// Runs `f` with a fresh executor over an in-memory transaction and bootstrapped catalog.
fn with_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let mut txn = MemTxn::new();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn drain(op: &mut dyn RowSource, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(r) = op.next(ex)? {
        out.push(r);
    }
    Ok(out)
}

#[test]
fn append_drains_children_in_order_and_rescans_all() -> Result<()> {
    with_ex(|ex| {
        let p1 = Rc::new(Cell::new(0usize));
        let r1 = Rc::new(Cell::new(0usize));
        let p2 = Rc::new(Cell::new(0usize));
        let r2 = Rc::new(Cell::new(0usize));
        let mut op = AppendOp {
            children: vec![
                VecSource::boxed(vec![int_row(1), int_row(2)], &p1, &r1),
                VecSource::boxed(vec![], &p2, &r2),
                VecSource::boxed(vec![int_row(3)], &p2, &r2),
            ],
            idx: 0,
            prune: None,
            live: None,
            cursor: None,
            place: None,
            partial_pos: 0,
        };
        let first = drain(&mut op, ex)?;
        assert_eq!(first, vec![int_row(1), int_row(2), int_row(3)]);
        assert_eq!(op.next(ex)?, None);
        op.rescan(ex, &[])?;
        assert_eq!(r1.get(), 1);
        assert_eq!(r2.get(), 2);
        let second = drain(&mut op, ex)?;
        assert_eq!(second, first);
        Ok(())
    })
}

#[test]
fn append_with_no_children_is_empty() -> Result<()> {
    with_ex(|ex| {
        let mut op = AppendOp { children: Vec::new(), idx: 0, prune: None, live: None, cursor: None, place: None, partial_pos: 0 };
        assert_eq!(op.next(ex)?, None);
        op.rescan(ex, &[])?;
        assert_eq!(op.next(ex)?, None);
        Ok(())
    })
}

#[test]
fn materialize_full_drain_then_replay_does_not_touch_child() -> Result<()> {
    with_ex(|ex| {
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let mut op = MaterializeOp {
            store: None,
            child: VecSource::boxed(vec![int_row(1), int_row(2), int_row(3)], &pulls, &rescans),
            buf: Vec::new(),
            walk: Walk::default(),
            child_done: false,
            epoch: None,
            param_free: false,
        };
        let first = drain(&mut op, ex)?;
        assert_eq!(first, vec![int_row(1), int_row(2), int_row(3)]);
        let pulls_after_fill = pulls.get();
        // Same epoch (no with_outer frame pushed since): replay from memory.
        op.rescan(ex, &[])?;
        let second = drain(&mut op, ex)?;
        assert_eq!(second, first);
        assert_eq!(pulls.get(), pulls_after_fill);
        assert_eq!(rescans.get(), 0);
        Ok(())
    })
}

#[test]
fn materialize_partial_consumption_keeps_buffer_on_rescan() -> Result<()> {
    with_ex(|ex| {
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let mut op = MaterializeOp {
            store: None,
            child: VecSource::boxed(vec![int_row(1), int_row(2), int_row(3)], &pulls, &rescans),
            buf: Vec::new(),
            walk: Walk::default(),
            child_done: false,
            epoch: None,
            param_free: false,
        };
        assert_eq!(op.next(ex)?, Some(int_row(1)));
        op.rescan(ex, &[])?;
        assert_eq!(rescans.get(), 0);
        let all = drain(&mut op, ex)?;
        assert_eq!(all, vec![int_row(1), int_row(2), int_row(3)]);
        assert_eq!(rescans.get(), 0);
        // Every child row was pulled exactly once, plus the terminating None.
        assert_eq!(pulls.get(), 4);
        Ok(())
    })
}

#[test]
fn materialize_refills_after_epoch_change() -> Result<()> {
    with_ex(|ex| {
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let mut op = MaterializeOp {
            store: None,
            child: VecSource::boxed(vec![int_row(7)], &pulls, &rescans),
            buf: Vec::new(),
            walk: Walk::default(),
            child_done: false,
            epoch: None,
            param_free: false,
        };
        let first = drain(&mut op, ex)?;
        assert_eq!(first, vec![int_row(7)]);
        // A parameter frame is pushed: the epoch changes, so the child must be rescanned.
        ex.with_outer(Rc::new(vec![Datum::Int4(1)]), |ex| op.rescan(ex, &[Datum::Int4(1)]))?;
        assert_eq!(rescans.get(), 1);
        let second = drain(&mut op, ex)?;
        assert_eq!(second, vec![int_row(7)]);
        Ok(())
    })
}

#[test]
fn materialize_empty_child_replays_nothing_new() -> Result<()> {
    with_ex(|ex| {
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let mut op = MaterializeOp {
            store: None,
            child: VecSource::boxed(Vec::new(), &pulls, &rescans),
            buf: Vec::new(),
            walk: Walk::default(),
            child_done: false,
            epoch: None,
            param_free: false,
        };
        assert_eq!(op.next(ex)?, None);
        let pulls_after_fill = pulls.get();
        op.rescan(ex, &[])?;
        assert_eq!(op.next(ex)?, None);
        assert_eq!(pulls.get(), pulls_after_fill);
        assert_eq!(rescans.get(), 0);
        Ok(())
    })
}

#[test]
fn filter_keeps_only_true_rows() -> Result<()> {
    with_ex(|ex| {
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let predicate = BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::BOOL, collation: 0 };
        let rows = vec![vec![Datum::Bool(true)], vec![Datum::Null], vec![Datum::Bool(false)]];
        let mut op = FilterOp { input: VecSource::boxed(rows, &pulls, &rescans), predicate, ticks: 0 };
        let out = drain(&mut op, ex)?;
        assert_eq!(out, vec![vec![Datum::Bool(true)]]);
        Ok(())
    })
}

#[test]
fn project_evaluates_expressions_per_row() -> Result<()> {
    with_ex(|ex| {
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let exprs = vec![BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 }];
        let rows = vec![int_row(4), int_row(5)];
        let mut op = ProjectOp { input: VecSource::boxed(rows, &pulls, &rescans), picks: picked_slots(&exprs), exprs, buf: Vec::new() };
        let out = drain(&mut op, ex)?;
        assert_eq!(out, vec![int_row(4), int_row(5)]);
        Ok(())
    })
}

#[test]
fn filter_and_project_next_into_reuse_buffers_and_match_next() -> Result<()> {
    with_ex(|ex| {
        // FilterOp::next_into skips non-true rows and reuses `out`.
        let pulls = Rc::new(Cell::new(0usize));
        let rescans = Rc::new(Cell::new(0usize));
        let pred = BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::BOOL, collation: 0 };
        let rows = vec![
            vec![Datum::Bool(false), Datum::Int4(1)],
            vec![Datum::Bool(true), Datum::Int4(2)],
            vec![Datum::Null, Datum::Int4(3)],
            vec![Datum::Bool(true), Datum::Int4(4)],
        ];
        let mut fop = FilterOp { input: VecSource::boxed(rows, &pulls, &rescans), predicate: pred, ticks: 0 };
        let mut buf = Vec::with_capacity(2);
        let ptr = buf.as_ptr();
        assert!(fop.next_into(ex, &mut buf)?);
        assert_eq!(buf, vec![Datum::Bool(true), Datum::Int4(2)]);
        assert!(fop.next_into(ex, &mut buf)?);
        assert_eq!(buf, vec![Datum::Bool(true), Datum::Int4(4)]);
        assert_eq!(buf.as_ptr(), ptr);
        assert!(!fop.next_into(ex, &mut buf)?);
        fop.rescan(ex, &[])?;
        assert!(fop.next_into(ex, &mut buf)?);
        assert_eq!(buf, vec![Datum::Bool(true), Datum::Int4(2)]);

        // ProjectOp::next_into with `picks = Some(...)` reuses both `self.buf` and `out`.
        let p_rows = vec![
            vec![Datum::Int4(10), Datum::Text("a".into()), Datum::Int4(20)],
            vec![Datum::Int4(30), Datum::Text("b".into()), Datum::Int4(40)],
        ];
        let exprs_pick = vec![
            BoundExpr { kind: ExprKind::InputRef(2), ty: TypeId::INT4, collation: 0 },
            BoundExpr { kind: ExprKind::InputRef(1), ty: TypeId::TEXT, collation: 0 },
        ];
        let mut pop_pick = ProjectOp {
            input: VecSource::boxed(p_rows.clone(), &pulls, &rescans),
            picks: picked_slots(&exprs_pick),
            exprs: exprs_pick,
            buf: Vec::new(),
        };
        let mut pbuf = Vec::with_capacity(2);
        let pptr = pbuf.as_ptr();
        assert!(pop_pick.next_into(ex, &mut pbuf)?);
        assert_eq!(pbuf, vec![Datum::Int4(20), Datum::Text("a".into())]);
        assert!(pop_pick.next_into(ex, &mut pbuf)?);
        assert_eq!(pbuf, vec![Datum::Int4(40), Datum::Text("b".into())]);
        assert_eq!(pbuf.as_ptr(), pptr);
        assert!(!pop_pick.next_into(ex, &mut pbuf)?);
        pop_pick.rescan(ex, &[])?;
        assert!(pop_pick.next_into(ex, &mut pbuf)?);
        assert_eq!(pbuf, vec![Datum::Int4(20), Datum::Text("a".into())]);

        // ProjectOp::next_into with duplicate slot (picks == None) evaluates exprs into `out`.
        let exprs_dup = vec![
            BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 },
            BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 },
        ];
        let mut pop_dup = ProjectOp {
            input: VecSource::boxed(p_rows, &pulls, &rescans),
            picks: picked_slots(&exprs_dup),
            exprs: exprs_dup,
            buf: Vec::new(),
        };
        assert!(pop_dup.picks.is_none());
        let mut dbuf = Vec::with_capacity(2);
        let dptr = dbuf.as_ptr();
        assert!(pop_dup.next_into(ex, &mut dbuf)?);
        assert_eq!(dbuf, vec![Datum::Int4(10), Datum::Int4(10)]);
        assert!(pop_dup.next_into(ex, &mut dbuf)?);
        assert_eq!(dbuf, vec![Datum::Int4(30), Datum::Int4(30)]);
        assert_eq!(dbuf.as_ptr(), dptr);
        assert!(!pop_dup.next_into(ex, &mut dbuf)?);
        Ok(())
    })
}

#[test]
fn parallel_append_cursor_claims_nonpartial_children_exclusively() -> Result<()> {
    with_ex(|ex| {
        let cursor = Arc::new(crate::node_gather::ParallelAppendCursor::new(vec![0, 1, 2], vec![3]));
        let make_worker = |place: &Arc<AtomicU64>| {
            let p = Rc::new(Cell::new(0usize));
            let r = Rc::new(Cell::new(0usize));
            AppendOp {
                children: vec![
                    VecSource::boxed(vec![int_row(10)], &p, &r),
                    VecSource::boxed(vec![int_row(20)], &p, &r),
                    VecSource::boxed(vec![int_row(30)], &p, &r),
                    VecSource::boxed(vec![int_row(99)], &p, &r),
                ],
                idx: usize::MAX,
                prune: None,
                live: None,
                cursor: Some(Arc::clone(&cursor)),
                place: Some(Arc::clone(place)),
                partial_pos: 0,
            }
        };
        let place0 = Arc::new(AtomicU64::new(0));
        let place1 = Arc::new(AtomicU64::new(0));
        let mut w0 = make_worker(&place0);
        let mut w1 = make_worker(&place1);
        let mut seen_nonpartial = Vec::new();
        // Worker 0 claims child 0, worker 1 claims child 1, worker 0 claims child 2.
        assert_eq!(w0.next(ex)?, Some(int_row(10)));
        seen_nonpartial.push(10);
        assert_eq!(place0.load(Ordering::Relaxed), 0);
        assert_eq!(w1.next(ex)?, Some(int_row(20)));
        seen_nonpartial.push(20);
        assert_eq!(place1.load(Ordering::Relaxed), 1u64 << 48);
        assert_eq!(w0.next(ex)?, Some(int_row(30)));
        seen_nonpartial.push(30);
        assert_eq!(place0.load(Ordering::Relaxed), 2u64 << 48);
        // Both workers see the partial child once all nonpartial children are claimed.
        assert_eq!(w1.next(ex)?, Some(int_row(99)));
        assert_eq!(w0.next(ex)?, Some(int_row(99)));
        assert_eq!(w0.next(ex)?, None);
        assert_eq!(w1.next(ex)?, None);
        assert_eq!(seen_nonpartial, vec![10, 20, 30]);
        Ok(())
    })
}
