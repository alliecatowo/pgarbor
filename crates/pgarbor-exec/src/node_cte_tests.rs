use super::*;
use std::cell::Cell;

use pgarbor_types::context::IoConfig;

use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;

/// Source yielding fixed rows; counts `next` calls.
struct Fixed {
    rows: Vec<Row>,
    pos: usize,
    calls: Rc<Cell<u32>>,
}

impl RowSource for Fixed {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        self.calls.set(self.calls.get() + 1);
        let r = self.rows.get(self.pos).cloned();
        self.pos += 1;
        Ok(r)
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.pos = 0;
        Ok(())
    }
}

/// Recursive term: for each working-table row `n < limit` yields `n + 1`.
struct Succ {
    wt: Rc<RefCell<Vec<Row>>>,
    limit: i32,
    out: Vec<Row>,
    pos: usize,
}

impl RowSource for Succ {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        let r = self.out.get(self.pos).cloned();
        self.pos += 1;
        Ok(r)
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        let limit = self.limit;
        let next: Vec<Row> = self
            .wt
            .borrow()
            .iter()
            .filter_map(|r| match r.first() {
                Some(Datum::Int4(n)) if *n < limit => Some(vec![Datum::Int4(*n + 1)]),
                _ => None,
            })
            .collect();
        self.out = next;
        self.pos = 0;
        Ok(())
    }
}

fn int_cte(id: u32, body: CteBodyRt, wt: Rc<RefCell<Vec<Row>>>) -> CteRt {
    CteRt {
        id,
        name: format!("c{id}"),
        columns: vec![OutCol { name: "n".into(), ty: TypeId::INT4 }],
        materialize: true,
        body,
        state: CteState::Pending,
        rows: Rc::new(Vec::new()),
        worktable: wt,
        stream: RecStream::default(),
        epoch: 0,
        reads: Vec::new(),
        params: None,
        restart: false,
        store: None,
        union: None,
    }
}

/// Build a session around `ctes`, run `steps`, and hand the CTE runtimes back.
fn exec_ctes(ctes: Vec<CteRt>, steps: impl FnOnce(&mut Executor) -> Result<()>) -> Result<Vec<CteRt>> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let g = NoGuc;
    let s = NoServices;
    let cell = Cell::new(12345);
    let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
    let mut txn = MemTxn::new();
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    rt.ctes = ctes;
    let mut ex = Executor::new(&mut rt, &mut cx);
    steps(&mut ex)?;
    drop(ex);
    Ok(rt.ctes)
}

fn drain_rows(ex: &mut Executor, op: &mut dyn RowSource) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(row) = op.next(ex)? {
        out.push(row);
    }
    Ok(out)
}

fn int_rows(rows: &Rc<Vec<Row>>) -> Vec<i32> {
    rows.iter()
        .map(|r| match r.first() {
            Some(Datum::Int4(n)) => *n,
            _ => -1,
        })
        .collect()
}

#[test]
fn recursive_union_all_yields_1_to_5() -> Result<()> {
    let wt = Rc::new(RefCell::new(Vec::new()));
    let calls = Rc::new(Cell::new(0));
    let nonrec = Fixed { rows: vec![vec![Datum::Int4(1)]], pos: 0, calls };
    let rec = Succ { wt: Rc::clone(&wt), limit: 5, out: Vec::new(), pos: 0 };
    let body = CteBodyRt::Recursive { non_recursive: Box::new(nonrec), recursive: Box::new(rec), union_all: true, collations: Vec::new() };
    let ctes = exec_ctes(vec![int_cte(0, body, wt)], |ex| ensure_cte(ex, 0))?;
    assert_eq!(ctes[0].state, CteState::Done);
    assert_eq!(int_rows(&ctes[0].rows), vec![1, 2, 3, 4, 5]);
    Ok(())
}

#[test]
fn shared_cte_is_executed_once() -> Result<()> {
    let calls = Rc::new(Cell::new(0));
    let q = Fixed { rows: vec![vec![Datum::Int4(7)]], pos: 0, calls: Rc::clone(&calls) };
    let wt = Rc::new(RefCell::new(Vec::new()));
    let ctes = exec_ctes(vec![int_cte(0, CteBodyRt::Query(Box::new(q)), wt)], |ex| {
        ensure_cte(ex, 0)?;
        ensure_cte(ex, 0)
    })?;
    // One row plus the terminating `None`, drained exactly once.
    assert_eq!(calls.get(), 2);
    assert_eq!(int_rows(&ctes[0].rows), vec![7]);
    Ok(())
}

#[test]
fn unreferenced_modify_cte_runs_eagerly() -> Result<()> {
    let calls = Rc::new(Cell::new(0));
    let m = Fixed { rows: Vec::new(), pos: 0, calls: Rc::clone(&calls) };
    let wt = Rc::new(RefCell::new(Vec::new()));
    let ctes = exec_ctes(vec![int_cte(0, CteBodyRt::Modify(Box::new(m)), wt)], run_modify_ctes)?;
    assert!(calls.get() >= 1);
    assert_eq!(ctes[0].state, CteState::Done);
    Ok(())
}

#[test]
fn cte_scan_replays_after_rescan() -> Result<()> {
    let calls = Rc::new(Cell::new(0));
    let q = Fixed { rows: vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]], pos: 0, calls };
    let wt = Rc::new(RefCell::new(Vec::new()));
    exec_ctes(vec![int_cte(0, CteBodyRt::Query(Box::new(q)), wt)], |ex| {
        let mut op = CteScanOp { cte_id: 0, filter: None, walk: Walk::default(), skipped: 0, removed: 0 };
        let first = drain_rows(ex, &mut op)?;
        assert_eq!(first.len(), 2);
        op.rescan(ex, &[])?;
        let again = drain_rows(ex, &mut op)?;
        assert_eq!(again.len(), 2);
        Ok(())
    })?;
    Ok(())
}

#[test]
fn union_recursion_deduplicates() -> Result<()> {
    let calls = Rc::new(Cell::new(0));
    let nonrec = Fixed {
        rows: vec![vec![Datum::Int4(1)], vec![Datum::Int4(1)], vec![Datum::Int4(2)]],
        pos: 0,
        calls,
    };
    let rec = Fixed { rows: Vec::new(), pos: 0, calls: Rc::new(Cell::new(0)) };
    let wt = Rc::new(RefCell::new(Vec::new()));
    let body = CteBodyRt::Recursive { non_recursive: Box::new(nonrec), recursive: Box::new(rec), union_all: false, collations: Vec::new() };
    let ctes = exec_ctes(vec![int_cte(0, body, wt)], |ex| ensure_cte(ex, 0))?;
    assert_eq!(int_rows(&ctes[0].rows), vec![1, 2]);
    Ok(())
}
