use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{PlanNode, TransitionScan, ValuesScan};
use pgarbor_sql::ir::{BoundExpr, ExprKind as IrKind};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual, eval_qual};
use crate::runtime::{Executor, Row, RowSource, Walk};

// ---------------------------------------------------------------------------------------------
// ValuesScan
// ---------------------------------------------------------------------------------------------

pub(super) enum ValuesRows {
    Const(Vec<Row>),
    Exprs(Vec<Vec<BoundExpr>>),
}

impl ValuesRows {
    #[inline]
    fn len(&self) -> usize {
        match self {
            ValuesRows::Const(rows) => rows.len(),
            ValuesRows::Exprs(rows) => rows.len(),
        }
    }
}

pub(super) struct ValuesScanSource {
    pub(super) rows: ValuesRows,
    pub(super) filter: Option<BoundExpr>,
    pub(super) walk: Walk,
    pub(super) counter: u32,
    /// When true, `ValuesRows::Const` rows are moved out via `std::mem::take` instead of cloned.
    /// Only safe for single-pass parents (`ModifyTable` INSERT) that never rewind or rescan.
    pub(super) drain: bool,
}

impl ValuesScanSource {
    /// The list `at`, evaluated directly into `out`, unless the filter rejects it.
    #[inline]
    fn output_into(&mut self, ex: &mut Executor, at: usize, out: &mut Row) -> Result<bool> {
        ex.tick(&mut self.counter)?;
        match &mut self.rows {
            ValuesRows::Const(rows) if self.drain => {
                *out = std::mem::take(&mut rows[at]);
            }
            ValuesRows::Const(rows) => {
                out.clone_from(&rows[at]);
            }
            ValuesRows::Exprs(rows) => {
                let cells = &rows[at];
                out.clear();
                if out.capacity() < cells.len() {
                    out.reserve(cells.len() - out.capacity());
                }
                for cell in cells {
                    match &cell.kind {
                        IrKind::Const(d) => out.push(d.clone()),
                        _ => out.push(eval(ex, cell, &[])?),
                    }
                }
            }
        }
        if let Some(filter) = &self.filter {
            eval_qual(ex, filter, out)
        } else {
            Ok(true)
        }
    }
}

impl RowSource for ValuesScanSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let mut row = Row::new();
        if self.next_into(ex, &mut row)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        let len = self.rows.len();
        while let Some(at) = self.walk.next(len) {
            if self.output_into(ex, at, out)? {
                return Ok(true);
            }
        }
        self.walk.end(len);
        Ok(false)
    }

    fn read_both_ways(&mut self) -> bool {
        !self.drain
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.drain {
            return Err(PgError::internal("drained ValuesScan cannot be read backwards"));
        }
        let mut row = Row::new();
        while let Some(at) = self.walk.prev() {
            if self.output_into(ex, at, &mut row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        if self.drain && !self.walk.is_at_start() {
            return Err(PgError::internal("drained ValuesScan cannot be rescanned"));
        }
        self.walk = Walk::default();
        Ok(())
    }
}

/// Scan of a transition table (PG `nodeNamedtuplestorescan.c`): the rows travel with the plan.
struct TransitionScanOp {
    rows: std::sync::Arc<Vec<Row>>,
    filter: Option<BoundExpr>,
    pos: usize,
    skipped: u32,
}

impl RowSource for TransitionScanOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(row) = self.rows.get(self.pos) {
            self.pos += 1;
            if eval_opt_qual(ex, &self.filter, row)? {
                return Ok(Some(row.clone()));
            }
            ex.tick(&mut self.skipped)?;
        }
        Ok(None)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.pos = 0;
        Ok(())
    }
}

pub fn build_transition_scan(n: &TransitionScan) -> Result<Box<dyn RowSource>> {
    Ok(Box::new(TransitionScanOp { rows: std::sync::Arc::clone(&n.table.rows), filter: n.filter.clone(), pos: 0, skipped: 0 }))
}

fn build_values_rows(n: &ValuesScan) -> ValuesRows {
    let all_const = n
        .rows
        .iter()
        .all(|r| r.iter().all(|c| matches!(c.kind, IrKind::Const(_))));
    if all_const {
        let mut const_rows = Vec::with_capacity(n.rows.len());
        for r in &n.rows {
            let mut row = Vec::with_capacity(r.len());
            for c in r {
                if let IrKind::Const(d) = &c.kind {
                    row.push(d.clone());
                }
            }
            const_rows.push(row);
        }
        ValuesRows::Const(const_rows)
    } else {
        ValuesRows::Exprs(n.rows.clone())
    }
}

/// Extract constant `VALUES` rows directly when there is no filter and every cell is a constant
/// datum, allowing single-pass `INSERT ... VALUES` to avoid wrapping and re-cloning every row.
pub(crate) fn extract_const_values_rows(n: &ValuesScan) -> Option<Vec<Row>> {
    if n.filter.is_some() {
        return None;
    }
    let all_const = n
        .rows
        .iter()
        .all(|r| r.iter().all(|c| matches!(c.kind, IrKind::Const(_))));
    if !all_const {
        return None;
    }
    let mut const_rows = Vec::with_capacity(n.rows.len());
    for r in &n.rows {
        let mut row = Vec::with_capacity(r.len());
        for c in r {
            if let IrKind::Const(d) = &c.kind {
                row.push(d.clone());
            }
        }
        const_rows.push(row);
    }
    Some(const_rows)
}

/// Build a single-pass `ValuesScan` that drains `ValuesRows::Const` rows with `std::mem::take`
/// instead of cloning each row.
pub(crate) fn build_values_scan_draining(n: &ValuesScan) -> Box<dyn RowSource> {
    let rows = build_values_rows(n);
    let drain = matches!(rows, ValuesRows::Const(_));
    Box::new(ValuesScanSource { rows, filter: n.filter.clone(), walk: Walk::default(), counter: 0, drain })
}

pub fn build_values_scan(_node: &PlanNode, n: &ValuesScan, _b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let rows = build_values_rows(n);
    Ok(Box::new(ValuesScanSource { rows, filter: n.filter.clone(), walk: Walk::default(), counter: 0, drain: false }))
}
