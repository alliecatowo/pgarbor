//! `ProjectSet` operator (`SELECT generate_series(1,3), a FROM t`).
//! Split from `node_func.rs`.
use pgarbor_common::Result;
use pgarbor_plan::plan::{PlanNode, ProjectSetNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::eval::eval;
use crate::eval_srf::{contains_srf, open_srf, SrfIter};
use crate::runtime::{Executor, Row, RowSource};

use super::FastIntSeries;

/// One output slot of a `ProjectSet` for the current input row.
pub(super) enum Slot {
    /// Non-set expression (its place in the target list), computed anew for every output row. As in PG it is
    /// computed once more by the call that finds every set exhausted, so a volatile call in it runs then too.
    /// Where an expression reads a set's result, PG computes these above the sets, and that call is not made.
    Plain(usize),
    /// Set expression: its iterator (`None` once exhausted).
    Srf(Option<SrfIter>),
    /// Inline fast iterator for `generate_series(int4/int8)`.
    IntSeries(Option<FastIntSeries>),
    /// Expression with set-returning calls nested inside it (`prepare_items`): the calls advance in
    /// lock step with the other slots, and the expression is evaluated over the input row extended
    /// with their current values (NULL once a call is exhausted).
    Nested { expr: BoundExpr, srfs: Vec<Option<SrfIter>>, values: Vec<Datum> },
}

/// A target-list item of `ProjectSet`, prepared once at build time.
pub(super) enum ProjItem {
    /// No set-returning call, or a top-level one (`Slot::Fixed` / `Slot::Srf`).
    Plain(BoundExpr),
    /// `expr` reads each set-returning call (`calls`, in order) from slot `width + j` of the extended row.
    Nested { expr: BoundExpr, calls: Vec<BoundExpr> },
}

/// Split each target expression into plain items and items with nested set-returning calls. Calls are
/// replaced by `InputRef(width + j)` and are not descended into (their arguments are evaluated when the
/// call is opened). Sub-plans are left alone: their own operator tree handles any set-returning call.
pub(super) fn prepare_items(exprs: &[BoundExpr], width: usize) -> Result<Vec<ProjItem>> {
    let mut items = Vec::with_capacity(exprs.len());
    for e in exprs {
        let top_level_srf = matches!(&e.kind, ExprKind::FuncCall(c) if c.retset);
        if top_level_srf || !contains_srf(e)? {
            items.push(ProjItem::Plain(e.clone()));
            continue;
        }
        let mut calls: Vec<BoundExpr> = Vec::new();
        let expr = e.clone().transform_down(&mut |node: BoundExpr| {
            let is_srf = matches!(&node.kind, ExprKind::FuncCall(c) if c.retset);
            if is_srf {
                let idx = width + calls.len();
                let ty = node.ty;
                calls.push(node);
                Ok((BoundExpr { kind: ExprKind::InputRef(idx as u32), ty, collation: 0 }, false))
            } else {
                let stop = matches!(&node.kind, ExprKind::SubPlan(_));
                Ok((node, !stop))
            }
        })?;
        items.push(ProjItem::Nested { expr, calls });
    }
    Ok(items)
}

/// Open the slots of one input row.
fn open_slots(ex: &mut Executor, items: &[ProjItem], row: &[Datum]) -> Result<Vec<Slot>> {
    let mut slots: Vec<Slot> = Vec::with_capacity(items.len());
    for (at, item) in items.iter().enumerate() {
        match item {
            ProjItem::Plain(e) => match &e.kind {
                ExprKind::FuncCall(call) if call.retset => {
                    if let Some(series) = FastIntSeries::try_open(ex, call, e.ty, row)? {
                        slots.push(Slot::IntSeries(Some(series)));
                    } else {
                        let it = open_srf(ex, call, e.ty, row)?;
                        slots.push(Slot::Srf(Some(it)));
                    }
                }
                _ => slots.push(Slot::Plain(at)),
            },
            ProjItem::Nested { expr, calls, .. } => {
                let mut srfs: Vec<Option<SrfIter>> = Vec::with_capacity(calls.len());
                for c in calls {
                    match &c.kind {
                        ExprKind::FuncCall(call) => srfs.push(Some(open_srf(ex, call, c.ty, row)?)),
                        _ => return Err(pgarbor_common::PgError::internal("ProjectSet nested call is not a function")),
                    }
                }
                let values = vec![Datum::Null; calls.len()];
                slots.push(Slot::Nested { expr: expr.clone(), srfs, values });
            }
        }
    }
    Ok(slots)
}

/// Next value of one set-returning iterator (`None` once exhausted; the iterator is then dropped).
fn advance(it: &mut Option<SrfIter>) -> Result<Option<Datum>> {
    let got = match it.as_mut() {
        Some(i) => i.next(),
        None => None,
    };
    match got {
        Some(v) => Ok(Some(v?)),
        None => {
            *it = None;
            Ok(None)
        }
    }
}

/// `ProjectSet` operator (module docs).
pub(super) struct ProjectSetOp {
    pub(super) input: Box<dyn RowSource>,
    pub(super) exprs: Vec<ProjItem>,
    /// Slots of the current input row; `None` when the next input row must be fetched.
    pub(super) slots: Option<(Row, Vec<Slot>)>,
    pub(super) done: bool,
    pub(super) ticks: u32,
}

impl RowSource for ProjectSetOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if self.done {
                return Ok(None);
            }
            ex.tick(&mut self.ticks)?;
            let (input_row, mut slots) = match self.slots.take() {
                Some(open) => open,
                None => match self.input.next(ex)? {
                    Some(input_row) => {
                        let slots = open_slots(ex, &self.exprs, &input_row)?;
                        (input_row, slots)
                    }
                    None => {
                        self.done = true;
                        return Ok(None);
                    }
                },
            };
            if let [Slot::IntSeries(series)] = slots.as_mut_slice() {
                let got = match series.as_mut() {
                    Some(s) => s.next_datum(),
                    None => None,
                };
                if let Some(d) = got {
                    self.slots = Some((input_row, slots));
                    return Ok(Some(vec![d]));
                }
                *series = None;
                continue;
            }
            let any_srf = slots.iter().any(|s| !matches!(s, Slot::Plain(_)));
            let above = slots.iter().any(|s| matches!(s, Slot::Nested { .. }));
            let mut out: Row = Vec::with_capacity(slots.len());
            // Output positions of nested items, evaluated once every set has been advanced.
            let mut pending: Vec<(usize, usize)> = Vec::new();
            let mut live = false;
            for (si, slot) in slots.iter_mut().enumerate() {
                match slot {
                    Slot::Plain(at) => {
                        pending.push((si, out.len()));
                        out.push(match &self.exprs[*at] {
                            ProjItem::Plain(e) if !above => eval(ex, e, &input_row)?,
                            _ => Datum::Null,
                        });
                    }
                    Slot::Srf(it) => match advance(it)? {
                        Some(v) => {
                            out.push(v);
                            live = true;
                        }
                        None => out.push(Datum::Null),
                    },
                    Slot::IntSeries(it) => {
                        let got = match it.as_mut() {
                            Some(s) => s.next_datum(),
                            None => None,
                        };
                        match got {
                            Some(v) => {
                                out.push(v);
                                live = true;
                            }
                            None => {
                                *it = None;
                                out.push(Datum::Null);
                            }
                        }
                    }
                    Slot::Nested { srfs, values, .. } => {
                        for (j, it) in srfs.iter_mut().enumerate() {
                            match advance(it)? {
                                Some(v) => {
                                    values[j] = v;
                                    live = true;
                                }
                                None => values[j] = Datum::Null,
                            }
                        }
                        pending.push((si, out.len()));
                        out.push(Datum::Null);
                    }
                }
            }
            // Without any SRF the input row produces exactly one output row; with SRFs, the input
            // row is finished once every one of them is exhausted (the loop then fetches the next).
            if live || !any_srf {
                for (si, oi) in pending {
                    match &slots[si] {
                        Slot::Nested { expr, values, .. } => {
                            let mut extended: Row = input_row.clone();
                            extended.extend(values.iter().cloned());
                            out[oi] = eval(ex, expr, &extended)?;
                        }
                        Slot::Plain(at) if above => {
                            if let ProjItem::Plain(e) = &self.exprs[*at] {
                                out[oi] = eval(ex, e, &input_row)?;
                            }
                        }
                        _ => {}
                    }
                }
                if any_srf {
                    self.slots = Some((input_row, slots));
                }
                return Ok(Some(out));
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)?;
        self.slots = None;
        self.done = false;
        Ok(())
    }
}

pub fn build_project_set(node: &PlanNode, n: &ProjectSetNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let input = b.child(&n.input)?;
    let exprs = prepare_items(&n.exprs, n.input.out.len())?;
    Ok(Box::new(ProjectSetOp { input, exprs, slots: None, done: false, ticks: 0 }))
}
