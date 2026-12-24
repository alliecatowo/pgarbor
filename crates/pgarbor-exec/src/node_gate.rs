//! A condition that reads no row is asked once per scan, before the input is read (PG gating `Result`).
use pgarbor_common::Result;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::Datum;

use crate::eval;
use crate::runtime::{Executor, Row, RowSource};

pub(crate) struct GateOp {
    input: Box<dyn RowSource>,
    predicate: BoundExpr,
    open: Option<bool>,
}

impl GateOp {
    pub(crate) fn new(input: Box<dyn RowSource>, predicate: BoundExpr) -> GateOp {
        GateOp { input, predicate, open: None }
    }

    fn is_open(&mut self, ex: &mut Executor) -> Result<bool> {
        if let Some(open) = self.open {
            return Ok(open);
        }
        let open = matches!(eval::eval(ex, &self.predicate, &[])?, Datum::Bool(true));
        self.open = Some(open);
        Ok(open)
    }
}

impl RowSource for GateOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.is_open(ex)? {
            return Ok(None);
        }
        self.input.next(ex)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        // The outer rows it may read have changed.
        self.open = None;
        self.input.rescan(ex, params)
    }

    fn positions(&self, out: &mut Vec<crate::runtime::RowPosition>) {
        self.input.positions(out);
    }

    fn read_both_ways(&mut self) -> bool {
        self.input.read_both_ways()
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.is_open(ex)? {
            return Ok(None);
        }
        self.input.prev(ex)
    }

    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.input.set_tuple_bound(ex, bound)
    }
}
