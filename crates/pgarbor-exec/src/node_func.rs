//! Function-driven operators (lease EXE-14): `FunctionScan` and `ProjectSet`. Evaluation of a single
//! set-returning call is `eval_srf::open_srf`. PG: `nodeFunctionscan.c`, `nodeProjectSet.c`.
//!
//! ## FunctionScan (`FROM f(...)`, `ROWS FROM (f(), g())`, `unnest(a, b)`, `WITH ORDINALITY`)
//! * On each (re)start evaluate every `FunctionItem::expr` (a `FuncCall`; a scalar non-SRF call yields
//!   exactly one row) over the EMPTY row (arguments may use `Param`/`OuterRef`) with
//!   `eval_srf::open_srf`.
//! * Zip the functions: row i = the i-th row of every function, a function that ran out contributes
//!   NULLs for all its `columns`; stop when ALL functions are exhausted. Each function value is expanded
//!   with `eval_srf::expand_record(value, item.columns.len())` when `columns.len() > 1`.
//! * Output row = concatenated function columns; with `with_ordinality` one trailing `Int8` (1-based
//!   row number). `filter` over the produced row.
//! * Strict SRFs with a NULL argument produce zero rows (handled inside `open_srf`).
//!
//! ## ProjectSet (`SELECT generate_series(1,3), a FROM t`, `SELECT unnest(arr) ...`)
//! For each input row evaluate `exprs`. An expression is a *set expression* if it is a top-level
//! `FuncCall` with `retset` (nested SRFs inside other expressions are rejected by the binder).
//! Non-set expressions are evaluated once per input row and repeated. Set expressions advance in LOCK
//! STEP (PG >= 10 semantics): output row k contains the k-th value of every set expression, finished
//! ones contribute NULL, and rows are produced until ALL set expressions are exhausted. An input row
//! for which every set expression yields zero rows produces no output at all. Composite results are
//! NOT expanded here (the planner puts a `FunctionScan` for `SELECT * FROM f()`).
//! Output width = `exprs.len()`.
use pgarbor_sql::ir::XmlOp;
use pgarbor_plan::plan::{FunctionItem, FunctionScan, PlanNode, ProjectSetNode};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExprKind, FuncCallExpr};
use pgarbor_types::{oids, Datum, TypeEnv};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual};
use crate::eval_srf::{contains_srf, expand_record, open_srf, open_srf_desc, SrfIter};
use crate::runtime::{Executor, Row, RowSource, Trail};
use crate::store_space::SharedStore;

/// Inline fast iterator for `generate_series(int4|int8, int4|int8[, int4|int8])`, matching
/// `pgarbor_types::func::series::IntSeries` without `Box<dyn Iterator>` dispatch or per-row
/// composite-type lookups.
#[derive(Clone, Copy)]
struct FastIntSeries {
    is_int8: bool,
    cur: i64,
    finish: i64,
    step: i64,
    done: bool,
}

impl FastIntSeries {
    fn matches(call: &FuncCallExpr, result_ty: pgarbor_types::TypeId) -> bool {
        if call.name != "generate_series" || !call.retset {
            return false;
        }
        match (call.func, result_ty.oid, call.args.len()) {
            (1067, oids::INT4, 2)
            | (1066, oids::INT4, 3)
            | (1069, oids::INT8, 2)
            | (1068, oids::INT8, 3) => true,
            _ => false,
        }
    }

    fn try_open(
        ex: &mut Executor,
        call: &FuncCallExpr,
        result_ty: pgarbor_types::TypeId,
        row: &[Datum],
    ) -> Result<Option<Self>> {
        if !Self::matches(call, result_ty) {
            return Ok(None);
        }
        let is_int8 = result_ty.oid == oids::INT8;
        let mut vals = [0i64; 3];
        for (i, arg) in call.args.iter().enumerate() {
            let d = eval(ex, arg, row)?;
            match d {
                Datum::Null => {
                    return Ok(Some(Self { is_int8, cur: 1, finish: 0, step: 1, done: true }));
                }
                Datum::Int4(v) if !is_int8 => vals[i] = i64::from(v),
                Datum::Int8(v) if is_int8 => vals[i] = v,
                _ => return Ok(None),
            }
        }
        let step = if call.args.len() == 3 { vals[2] } else { 1 };
        if step == 0 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "step size cannot equal zero"));
        }
        Ok(Some(Self { is_int8, cur: vals[0], finish: vals[1], step, done: false }))
    }

    #[inline]
    fn next_datum(&mut self) -> Option<Datum> {
        if self.done {
            return None;
        }
        let more = if self.step > 0 { self.cur <= self.finish } else { self.cur >= self.finish };
        if !more {
            self.done = true;
            return None;
        }
        let value = self.cur;
        match self.cur.checked_add(self.step) {
            Some(next) => self.cur = next,
            None => self.done = true,
        }
        Some(if self.is_int8 { Datum::Int8(value) } else { Datum::Int4(value as i32) })
    }
}

fn is_known_scalar_oid(oid: u32) -> bool {
    matches!(
        oid,
        oids::BOOL
            | oids::CHAR
            | oids::INT2
            | oids::INT4
            | oids::INT8
            | oids::OID
            | oids::FLOAT4
            | oids::FLOAT8
            | oids::TEXT
            | oids::VARCHAR
            | oids::BPCHAR
            | oids::BYTEA
            | oids::NUMERIC
            | oids::DATE
            | oids::TIME
            | oids::TIMETZ
            | oids::TIMESTAMP
            | oids::TIMESTAMPTZ
            | oids::INTERVAL
            | oids::UUID
            | oids::JSON
            | oids::JSONB
    )
}

/// `FunctionScan` operator. Owns copies of the function items and the filter (runtime docs).
struct FunctionScanOp {
    funcs: Vec<FunctionItem>,
    with_ordinality: bool,
    filter: Option<BoundExpr>,
    /// `None` = not started since the last (re)start; `Some` = one iterator per function, `None`
    /// inside once that function is exhausted. Taken out while a row is being pulled.
    iters: Option<Vec<Option<SrfIter>>>,
    /// Inline fast path for a single `generate_series(int4/int8)` scan with no ordinality/filter.
    fast_series: Option<FastIntSeries>,
    can_fast_series: bool,
    /// Set once every function is exhausted: further pulls return `None`.
    done: bool,
    /// Rows produced before the filter (the ordinality counter).
    ordinal: i64,
    ticks: u32,
    /// With statistics: what `JSON_TABLE` or `XMLTABLE` keeps (PG `TableFuncScan`).
    store: Option<SharedStore>,
    /// The functions whose results outlive a rescan: PG calls a function again only if a parameter it
    /// reads changed, so a call without outer references runs once even beside lateral ones.
    keep_results: Vec<bool>,
    results: Vec<Option<std::rc::Rc<Vec<Datum>>>>,
    /// The rows read so far, when the scan also goes backwards.
    trail: Option<Trail<Row>>,
}

/// PG `tupledesc_match`: a returned record has the attributes the column definition list promises. A
/// value carries no type name, so only the types that have a representation of their own are told apart.
fn check_returned_row(ex: &mut Executor, fields: &[Datum], columns: &[pgarbor_types::TypeId]) -> Result<()> {
    use pgarbor_types::oids;
    let mismatch = |detail: String| {
        pgarbor_common::PgError::new(
            pgarbor_common::SqlState::DATATYPE_MISMATCH,
            "function return row and query-specified return row do not match",
        )
        .with_detail(detail)
    };
    if fields.len() != columns.len() {
        let plural = if fields.len() == 1 { "" } else { "s" };
        return Err(mismatch(format!(
            "Returned row contains {} attribute{plural}, but query expects {}.",
            fields.len(),
            columns.len()
        )));
    }
    let env = &ex.se().env;
    for (i, (value, column)) in fields.iter().zip(columns).enumerate() {
        let returned = match value {
            Datum::Bool(_) => oids::BOOL,
            Datum::Int2(_) => oids::INT2,
            Datum::Int4(_) => oids::INT4,
            Datum::Int8(_) => oids::INT8,
            Datum::Float4(_) => oids::FLOAT4,
            Datum::Float8(_) => oids::FLOAT8,
            Datum::Numeric(_) => oids::NUMERIC,
            _ => continue,
        };
        let expected = pgarbor_types::registry::base_type(env, column.oid);
        // pg_lsn, tid and xid8 are held as 64-bit integers.
        if matches!(expected, oids::PG_LSN | oids::TID | oids::XID8) && returned == oids::INT8 {
            continue;
        }
        if expected != returned {
            return Err(mismatch(format!(
                "Returned type {} at ordinal position {}, but query expects {}.",
                pgarbor_types::names::display_name(env, returned),
                i + 1,
                pgarbor_types::names::display_name(env, column.oid)
            )));
        }
    }
    Ok(())
}

impl FunctionScanOp {
    /// The rows of `JSON_TABLE` or `XMLTABLE`, which PG puts into a store before it returns the first one.
    fn keep(&self, ex: &Executor, rows: &[Row]) {
        if let Some(store) = &self.store {
            let mut store = store.borrow_mut();
            store.open();
            for row in rows {
                store.add(ex.cx, row);
            }
        }
    }

    /// Evaluate every function over the empty row (module docs).
    fn start(&mut self, ex: &mut Executor) -> Result<Vec<Option<SrfIter>>> {
        let mut iters: Vec<Option<SrfIter>> = Vec::with_capacity(self.funcs.len());
        for (i, item) in self.funcs.iter().enumerate() {
            if let Some(Some(kept)) = self.results.get(i) {
                iters.push(Some(replay(kept.clone())));
                continue;
            }
            let it: SrfIter = match &item.expr.kind {
                ExprKind::FuncCall(call) => {
                    let desc: Option<Vec<(String, pgarbor_types::TypeId)>> = (item.expr.ty.oid == pgarbor_types::oids::RECORD)
                        .then(|| item.names.iter().cloned().zip(item.columns.iter().copied()).collect());
                    open_srf_desc(ex, call, item.expr.ty, &[], desc.as_deref())?
                }
                ExprKind::JsonTable(table) => {
                    let rows = crate::eval_json::json_table_rows(ex, table, &[])?;
                    self.keep(ex, &rows);
                    Box::new(rows.into_iter().map(|r| Ok(Datum::record(r))))
                }
                ExprKind::Xml(table) if matches!(table.op, XmlOp::Table { .. }) => {
                    let rows = crate::eval_xml::table_rows(ex, table, &[])?;
                    self.keep(ex, &rows);
                    Box::new(rows.into_iter().map(|r| Ok(Datum::record(r))))
                }
                _ => {
                    // Not a call (defensive): a scalar expression yields exactly one row.
                    let v = eval(ex, &item.expr, &[])?;
                    let once: SrfIter = Box::new(std::iter::once(Ok(v)));
                    once
                }
            };
            let it = match self.results.get_mut(i) {
                Some(slot) if self.keep_results.get(i) == Some(&true) => {
                    let all = std::rc::Rc::new(it.collect::<Result<Vec<Datum>>>()?);
                    *slot = Some(all.clone());
                    replay(all)
                }
                _ => it,
            };
            iters.push(Some(it));
        }
        Ok(iters)
    }

    /// Zip the next row of every function (module docs), without the filter.
    fn pull(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        if let Some(series) = &mut self.fast_series {
            return match series.next_datum() {
                Some(d) => Ok(Some(vec![d])),
                None => {
                    self.done = true;
                    self.fast_series = None;
                    Ok(None)
                }
            };
        }
        if self.iters.is_none()
            && self.can_fast_series
            && let [item] = self.funcs.as_slice()
            && let ExprKind::FuncCall(call) = &item.expr.kind
            && let Some(mut series) = FastIntSeries::try_open(ex, call, item.expr.ty, &[])?
        {
            return match series.next_datum() {
                Some(d) => {
                    self.fast_series = Some(series);
                    Ok(Some(vec![d]))
                }
                None => {
                    self.done = true;
                    Ok(None)
                }
            };
        }
        let mut iters = match self.iters.take() {
            Some(v) => v,
            None => self.start(ex)?,
        };
        let mut row: Row = Vec::with_capacity(self.funcs.len() + usize::from(self.with_ordinality));
        let mut live = false;
        for (item, slot) in self.funcs.iter().zip(iters.iter_mut()) {
            let width = item.columns.len();
            let got = match slot.as_mut() {
                Some(it) => it.next(),
                None => None,
            };
            match got {
                Some(value) => {
                    live = true;
                    let value = value?;
                    let composite = item.expr.ty.oid == pgarbor_types::oids::RECORD
                        || (!is_known_scalar_oid(item.expr.ty.oid)
                            && ex.se().env.composite_fields(item.expr.ty.oid).is_some());
                    if composite {
                        let value = crate::record_check::readable(&ex.cx, item.expr.ty.oid, value)?;
                        // The columns of a column definition list are live attributes. Those of a named type
                        // keep a place for each dropped one.
                        let value = if item.expr.ty.oid == pgarbor_types::oids::RECORD {
                            crate::record_check::live_values(&ex.cx, item.expr.ty.oid, value)
                        } else {
                            value
                        };
                        if let (pgarbor_types::oids::RECORD, Datum::Record(fields)) = (item.expr.ty.oid, &value) {
                            check_returned_row(ex, fields, &item.columns)?;
                        }
                        match value {
                            Datum::Record(fields) if fields.len() == width => row.extend(fields),
                            // A row built from the live attributes only.
                            Datum::Record(fields) if ex.se().env.composite_fields(item.expr.ty.oid).is_some_and(|desc| {
                                desc.len() == width && desc.iter().filter(|a| !a.dropped).count() == fields.len()
                            }) => {
                                let desc = ex.se().env.composite_fields(item.expr.ty.oid).unwrap_or_default();
                                let mut live = fields.into_iter();
                                row.extend(desc.iter().map(|a| if a.dropped { Datum::Null } else { live.next().unwrap_or(Datum::Null) }));
                            }
                            Datum::Null => row.extend(vec![Datum::Null; width]),
                            _ => return Err(pgarbor_common::PgError::internal("function composite result does not match its declared columns")),
                        }
                    } else if width > 1 {
                        row.extend(expand_record(value, width)?);
                    } else if width == 1 {
                        row.push(value);
                    }
                }
                None => {
                    *slot = None;
                    for _ in 0..width {
                        row.push(Datum::Null);
                    }
                }
            }
        }
        if !live {
            self.done = true;
            return Ok(None);
        }
        self.ordinal += 1;
        if self.with_ordinality {
            row.push(Datum::Int8(self.ordinal));
        }
        self.iters = Some(iters);
        Ok(Some(row))
    }
}

fn replay(values: std::rc::Rc<Vec<Datum>>) -> SrfIter {
    let mut next = 0;
    Box::new(std::iter::from_fn(move || {
        let value = values.get(next).cloned()?;
        next += 1;
        Some(Ok(value))
    }))
}

impl RowSource for FunctionScanOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            let row = match self.trail.as_mut().and_then(Trail::next) {
                Some(seen) => seen,
                None => {
                    if self.done {
                        self.trail.iter_mut().for_each(Trail::end);
                        return Ok(None);
                    }
                    ex.tick(&mut self.ticks)?;
                    let Some(row) = self.pull(ex)? else {
                        self.trail.iter_mut().for_each(Trail::end);
                        return Ok(None);
                    };
                    if let Some(trail) = &mut self.trail {
                        trail.add(row.clone());
                    }
                    row
                }
            };
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
        }
    }

    fn read_both_ways(&mut self) -> bool {
        self.trail.get_or_insert_with(Trail::new);
        true
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(row) = self.trail.as_mut().and_then(Trail::prev) {
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn rescan(&mut self, _ex: &mut Executor, params: &[Datum]) -> Result<()> {
        // PG calls the functions again only for other parameters.
        if let Some(trail) = self.trail.as_mut().filter(|_| params.is_empty()) {
            trail.rewind();
            return Ok(());
        }
        // The functions are re-evaluated on the next pull, so `OuterRef`s in their arguments see the
        // parameter frame in force then (runtime docs: the parent pushes it with `with_outer`).
        self.iters = None;
        self.fast_series = None;
        self.done = false;
        self.ordinal = 0;
        if let Some(store) = &self.store {
            store.borrow_mut().renew();
        }
        Ok(())
    }
}

/// One output slot of a `ProjectSet` for the current input row.
enum Slot {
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
enum ProjItem {
    /// No set-returning call, or a top-level one (`Slot::Fixed` / `Slot::Srf`).
    Plain(BoundExpr),
    /// `expr` reads each set-returning call (`calls`, in order) from slot `width + j` of the extended row.
    Nested { expr: BoundExpr, calls: Vec<BoundExpr> },
}

/// Split each target expression into plain items and items with nested set-returning calls. Calls are
/// replaced by `InputRef(width + j)` and are not descended into (their arguments are evaluated when the
/// call is opened). Sub-plans are left alone: their own operator tree handles any set-returning call.
fn prepare_items(exprs: &[BoundExpr], width: usize) -> Result<Vec<ProjItem>> {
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
struct ProjectSetOp {
    input: Box<dyn RowSource>,
    exprs: Vec<ProjItem>,
    /// Slots of the current input row; `None` when the next input row must be fetched.
    slots: Option<(Row, Vec<Slot>)>,
    done: bool,
    ticks: u32,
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

pub fn build_function_scan(node: &PlanNode, n: &FunctionScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    // A leaf: no children to build (and no node numbering beyond this node's own).
    let table = matches!(n.funcs.as_slice(), [f] if match &f.expr.kind {
        ExprKind::JsonTable(_) => true,
        ExprKind::Xml(xml) => matches!(xml.op, XmlOp::Table { .. }),
        _ => false,
    });
    let store = if table { b.store(node.out_types()) } else { None };
    // PG keeps the rows the functions returned and replays them on rescan unless a parameter the
    // functions read changed, so no function runs again. The filter is evaluated above the kept rows,
    // on every pass. A scan that runs once streams, unless a volatile function asks for the store.
    let volatile = n.funcs.iter().any(|f| pgarbor_plan::pushdown::is_volatile(&f.expr));
    let kept_whole = volatile || b.again;
    let reads_params = |f: &FunctionItem| f.expr.any(&mut |x| matches!(x.kind, ExprKind::OuterRef(_) | ExprKind::SubPlan(_)));
    let param_free = !n.funcs.iter().any(reads_params);
    // A scan without parameters keeps whole rows below; otherwise each such function keeps its own.
    let keep_results: Vec<bool> = n.funcs.iter().map(|f| kept_whole && !param_free && !reads_params(f)).collect();
    let filter = if kept_whole { None } else { n.filter.clone() };
    let can_fast_series = !n.with_ordinality
        && filter.is_none()
        && keep_results.first() != Some(&true)
        && matches!(n.funcs.as_slice(), [f] if f.columns.len() == 1
            && matches!(&f.expr.kind, ExprKind::FuncCall(c) if FastIntSeries::matches(c, f.expr.ty)));
    let scan: Box<dyn RowSource> = Box::new(FunctionScanOp {
        funcs: n.funcs.clone(),
        with_ordinality: n.with_ordinality,
        filter,
        iters: None,
        fast_series: None,
        can_fast_series,
        done: false,
        ordinal: 0,
        ticks: 0,
        store,
        results: vec![None; keep_results.len()],
        keep_results,
        trail: None,
    });
    if !kept_whole {
        return Ok(scan);
    }
    let kept = crate::node_basic::materialize(scan, param_free, None);
    Ok(match &n.filter {
        Some(predicate) => crate::node_basic::filter(kept, predicate.clone()),
        None => kept,
    })
}

pub fn build_project_set(node: &PlanNode, n: &ProjectSetNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let input = b.child(&n.input)?;
    let exprs = prepare_items(&n.exprs, n.input.out.len())?;
    Ok(Box::new(ProjectSetOp { input, exprs, slots: None, done: false, ticks: 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use pgarbor_sql::ir::FuncCallExpr;
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// OID of `generate_series(integer, integer)` (contracts/reference/pg18/pg_proc.csv).
    const GENERATE_SERIES_INT4: u32 = 1067;
    /// OID of `unnest(anyarray)` (contracts/reference/pg18/pg_proc.csv).
    const UNNEST_ANYARRAY: u32 = 2331;

    fn int4(v: i32) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Int4(v)), ty: TypeId::INT4, collation: 0 }
    }

    fn null_of(ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Null), ty, collation: 0 }
    }

    fn srf(oid: u32, name: &str, args: Vec<BoundExpr>, ty: TypeId) -> BoundExpr {
        BoundExpr {
            kind: ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: oid,
                name: name.to_string(),
                args,
                variadic: false,
                retset: true,
                volatility: Volatility::Immutable,
                strict: true,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false, written_args: None,
            })),
            ty,
            collation: 0,
        }
    }

    fn gen_series(a: i32, b: i32) -> BoundExpr {
        srf(GENERATE_SERIES_INT4, "generate_series", vec![int4(a), int4(b)], TypeId::INT4)
    }

    /// Input of exactly one empty row (a source for ProjectSet tests).
    struct OneRow {
        done: bool,
    }

    impl RowSource for OneRow {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            if self.done {
                return Ok(None);
            }
            self.done = true;
            Ok(Some(Vec::new()))
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.done = false;
            Ok(())
        }
    }

    fn with_ex<T>(f: impl FnOnce(&mut Executor) -> T) -> T {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
        let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn drain(op: &mut impl RowSource, ex: &mut Executor) -> Vec<Row> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex).expect("next row") {
            out.push(r);
        }
        out
    }

    fn func_scan(funcs: Vec<FunctionItem>, with_ordinality: bool) -> FunctionScanOp {
        let can_fast_series = !with_ordinality
            && matches!(funcs.as_slice(), [f] if f.columns.len() == 1
                && matches!(&f.expr.kind, ExprKind::FuncCall(c) if FastIntSeries::matches(c, f.expr.ty)));
        FunctionScanOp {
            funcs,
            with_ordinality,
            filter: None,
            iters: None,
            fast_series: None,
            can_fast_series,
            done: false,
            ordinal: 0,
            store: None,
            keep_results: Vec::new(),
            results: Vec::new(),
            ticks: 0,
            trail: None,
        }
    }

    fn item(expr: BoundExpr) -> FunctionItem {
        FunctionItem { expr, columns: vec![TypeId::INT4], names: vec!["x".to_string()] }
    }

    #[test]
    fn project_set_lock_step_pads_with_null() {
        with_ex(|ex| {
            let mut op = ProjectSetOp {
                input: Box::new(OneRow { done: false }),
                exprs: prepare_items(&[gen_series(1, 3), gen_series(1, 2)], 0).expect("items"),
                slots: None,
                done: false,
                ticks: 0,
            };
            let rows = drain(&mut op, ex);
            assert_eq!(
                rows,
                vec![
                    vec![Datum::Int4(1), Datum::Int4(1)],
                    vec![Datum::Int4(2), Datum::Int4(2)],
                    vec![Datum::Int4(3), Datum::Null],
                ]
            );
        });
    }

    #[test]
    fn project_set_repeats_non_set_expression() {
        with_ex(|ex| {
            let mut op = ProjectSetOp {
                input: Box::new(OneRow { done: false }),
                exprs: prepare_items(&[int4(7), gen_series(1, 2)], 0).expect("items"),
                slots: None,
                done: false,
                ticks: 0,
            };
            let rows = drain(&mut op, ex);
            assert_eq!(rows, vec![vec![Datum::Int4(7), Datum::Int4(1)], vec![Datum::Int4(7), Datum::Int4(2)]]);
        });
    }

    #[test]
    fn project_set_unnest_of_null_array_yields_no_rows() {
        with_ex(|ex| {
            let arr_ty = TypeId::INT4_ARRAY;
            let mut op = ProjectSetOp {
                input: Box::new(OneRow { done: false }),
                exprs: prepare_items(&[srf(UNNEST_ANYARRAY, "unnest", vec![null_of(arr_ty)], TypeId::INT4)], 0).expect("items"),
                slots: None,
                done: false,
                ticks: 0,
            };
            assert!(drain(&mut op, ex).is_empty());
        });
    }

    #[test]
    fn function_scan_rows_from_pads_with_null() {
        with_ex(|ex| {
            let mut op = func_scan(vec![item(gen_series(1, 3)), item(gen_series(1, 2))], false);
            let rows = drain(&mut op, ex);
            assert_eq!(
                rows,
                vec![
                    vec![Datum::Int4(1), Datum::Int4(1)],
                    vec![Datum::Int4(2), Datum::Int4(2)],
                    vec![Datum::Int4(3), Datum::Null],
                ]
            );
        });
    }

    #[test]
    fn function_scan_with_ordinality_numbers_rows() {
        with_ex(|ex| {
            let mut op = func_scan(vec![item(gen_series(1, 2))], true);
            let rows = drain(&mut op, ex);
            assert_eq!(
                rows,
                vec![vec![Datum::Int4(1), Datum::Int8(1)], vec![Datum::Int4(2), Datum::Int8(2)]]
            );
        });
    }

    #[test]
    fn function_scan_strict_null_argument_yields_no_rows() {
        with_ex(|ex| {
            let call = srf(GENERATE_SERIES_INT4, "generate_series", vec![null_of(TypeId::INT4), int4(3)], TypeId::INT4);
            let mut op = func_scan(vec![item(call)], false);
            assert!(drain(&mut op, ex).is_empty());
        });
    }

    #[test]
    fn function_scan_rescan_restarts_and_resets_ordinality() {
        with_ex(|ex| {
            let mut op = func_scan(vec![item(gen_series(1, 2))], true);
            let first = drain(&mut op, ex);
            op.rescan(ex, &[]).expect("rescan");
            let second = drain(&mut op, ex);
            assert_eq!(first, second);
            assert_eq!(second.len(), 2);
        });
    }

    #[test]
    fn fast_int_series_matches_semantics_for_int4_int8_null_zero_step_and_overflow() {
        with_ex(|ex| {
            // ProjectSet single-slot fast path (int4).
            let mut op = ProjectSetOp {
                input: Box::new(OneRow { done: false }),
                exprs: prepare_items(&[gen_series(1, 4)], 0).expect("items"),
                slots: None,
                done: false,
                ticks: 0,
            };
            assert_eq!(
                drain(&mut op, ex),
                vec![
                    vec![Datum::Int4(1)],
                    vec![Datum::Int4(2)],
                    vec![Datum::Int4(3)],
                    vec![Datum::Int4(4)],
                ]
            );
            // Overflow stops cleanly without error.
            let ovf = srf(1067, "generate_series", vec![int4(i32::MAX - 1), int4(i32::MAX)], TypeId::INT4);
            let mut op = func_scan(vec![item(ovf)], false);
            assert_eq!(
                drain(&mut op, ex),
                vec![vec![Datum::Int4(i32::MAX - 1)], vec![Datum::Int4(i32::MAX)]]
            );
            // int8 with negative step.
            let int8_expr = |v| BoundExpr { kind: ExprKind::Const(Datum::Int8(v)), ty: TypeId::INT8, collation: 0 };
            let desc = srf(1068, "generate_series", vec![int8_expr(5), int8_expr(1), int8_expr(-2)], TypeId::INT8);
            let mut op = func_scan(vec![FunctionItem { expr: desc, columns: vec![TypeId::INT8], names: vec!["x".into()] }], false);
            assert_eq!(
                drain(&mut op, ex),
                vec![vec![Datum::Int8(5)], vec![Datum::Int8(3)], vec![Datum::Int8(1)]]
            );
            // Zero step returns 22023.
            let zero = srf(1066, "generate_series", vec![int4(1), int4(3), int4(0)], TypeId::INT4);
            let mut op = func_scan(vec![item(zero)], false);
            let err = op.next(ex).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
            assert_eq!(err.message, "step size cannot equal zero");
            // NULL arg returns empty.
            let null_gs = srf(1067, "generate_series", vec![null_of(TypeId::INT4), int4(5)], TypeId::INT4);
            let mut op = func_scan(vec![item(null_gs)], false);
            assert!(drain(&mut op, ex).is_empty());
        });
    }
}
