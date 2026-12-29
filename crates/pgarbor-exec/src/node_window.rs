//! Window aggregation operator (lease EXE-20, sonnet). PG: `nodeWindowAgg.c`. Layout: plan.rs
//! `WindowAggNode`: input sorted by `partition_by` then `order_by`; output row = input row ++ one
//! value per `funcs`.
//!
//! ## Algorithm
//! 1. Read input rows into a partition buffer until the `partition_by` expressions (evaluated per
//!    row, compared with `compare::not_distinct`) change or the input ends. (A partition is held in
//!    memory entirely: no spilling in v1.)
//! 2. Build `window_funcs::WinPartition`: evaluate the `order_by` key values for every row (via
//!    `sortutil::eval_keys`) and compute peer groups (consecutive rows whose keys are equal under
//!    `compare::not_distinct`; all rows are peers when there is no ORDER BY).
//! 3. For each row `i`, in order, compute its frame [`WinFrame`](crate::window_funcs::WinFrame) from `frame`
//!    ([`FrameSpec`](pgarbor_plan::plan::FrameSpec); offset expressions are evaluated once per scan, before the
//!    first row is read: a NULL offset -> 22004 `frame starting offset must not be null`/`frame ending offset must
//!    not be null`, for ROWS and GROUPS a negative one -> 22013 `frame starting offset must not be negative`
//!    (ending likewise)):
//!    * `ROWS`: start/end are row counts relative to `i` (`UNBOUNDED PRECEDING` = 0, `UNBOUNDED
//!      FOLLOWING` = len, `CURRENT ROW` = i itself, `N PRECEDING` = i - N, `N FOLLOWING` = i + N), clamped to
//!      `[0, len]`; end is exclusive (+1).
//!    * `GROUPS`: offsets count peer GROUPS: `CURRENT ROW` start = start of i's peer group, end = end of
//!      i's peer group; `N PRECEDING/FOLLOWING` move by whole groups.
//!    * `RANGE`: `CURRENT ROW` = peer group boundaries; `UNBOUNDED` as above; `N PRECEDING/FOLLOWING`
//!      asks the `in_range` support function of the key and offset types whether a row is inside, which also
//!      refuses negative offsets; NULL keys frame only their peers.
//!      Without ORDER BY only `UNBOUNDED`/`CURRENT ROW` are legal (the binder enforces).
//!    * `EXCLUDE CURRENT ROW` removes row i; `GROUP` removes i's peer group; `TIES` removes the peers
//!      except i. An empty or inverted range gives an empty frame.
//!    * The default frame (no frame clause, `frame_is_default`) arrives as `RANGE UNBOUNDED
//!      PRECEDING .. CURRENT ROW` with ORDER BY, or the whole partition without.
//! 4. For each `WindowCall` of `funcs`:
//!    * pure window function (`window_funcs::is_pure_window_function(name)`): `window_funcs::
//!      eval_window_func(ex, call, &part, i, &frame)`;
//!    * aggregate (`is_agg`): result over the frame rows with `pgarbor_types::agg::make_aggregate`:
//!      evaluate `call.filter` and `call.args` per frame row, skip filtered rows, `transition`, then
//!      `finalize`. Optimize the common growing frame (start fixed, end moving forward) by feeding only
//!      new rows; for sliding frames use `AggState::retract` when it returns `Ok(true)`, otherwise
//!      recompute the frame from scratch. `star` aggregates (`count(*) OVER`) take no args.
//! 5. Emit `input_row ++ results`; rows are emitted in input order, one per `next` call.
//!    `rescan(params)` clears buffers and rescans the input.
use std::borrow::Cow;
use pgarbor_common::ids::FIRST_NORMAL_OID;
use pgarbor_types::catalog_data::Volatility;
use std::collections::VecDeque;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{FrameSpec, PlanNode, WindowAggNode, WindowCall};
use pgarbor_sql::ir::{BoundExpr, ExprKind, FrameBound, FrameExclusion, FrameUnits, OpRef};
use crate::node_agg::user_window_aggregate;
use pgarbor_types::agg::{make_aggregate, AggSpec, AggState};
use pgarbor_types::catalog_data::{builtin_aggregate, procs_named};
use pgarbor_catalog::index_am::{default_opclass, opclass_family};
use pgarbor_catalog::model::IndexMethod;
use pgarbor_catalog::CatalogEnv;
use pgarbor_types::compare::not_distinct;
use pgarbor_types::context::{FuncCtx, TypeEnv};
use pgarbor_types::registry::base_type;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::{Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_exprs, eval_opt_qual};
use crate::eval_call::{call_operator, with_collated_ctx};
use crate::memory_model::work_mem;
use crate::runtime::{Executor, Row, RowSource};
use crate::sortutil::{eval_keys, SortKeyRt};
use crate::spill::{estimate_row_bytes, SpillDiskUsage, SpillRunReader, SpillRunWriter};
use crate::store_space::{SharedStore, WindowReads};
use crate::window_funcs::{eval_window_func, is_pure_window_function, ntile_column, WinFrame, WinPartition};

/// PG `ERRCODE_INVALID_PRECEDING_OR_FOLLOWING_SIZE` (22013), raised by `nodeWindowAgg.c` for negative frame offsets.
const INVALID_PRECEDING_OR_FOLLOWING_SIZE: SqlState = SqlState(*b"22013");

/// A frame bound with its offset (if any) evaluated for the current row.
enum Bd {
    UnPre,
    Pre(Datum, TypeId),
    Cur,
    Fol(Datum, TypeId),
    UnFol,
}

/// Peer groups of one partition: `groups[g] = (first row, one past last row)`, `group_of[i]` = g of row i.
struct Peers {
    group_of: Vec<usize>,
    groups: Vec<(usize, usize)>,
}

impl Peers {
    fn start(&self, i: usize) -> usize {
        self.groups[self.group_of[i]].0
    }
    fn end(&self, i: usize) -> usize {
        self.groups[self.group_of[i]].1
    }
}

/// The window definition copied out of the plan node (operators own their data).
struct WinSpec {
    partition_by: Vec<BoundExpr>,
    part_types: Vec<(TypeId, Oid)>,
    order_keys: Vec<SortKeyRt>,
    frame: FrameSpec,
    funcs: Vec<WindowCall>,
}

/// The `in_range` support function (`BTINRANGE_PROC = 3`) for a sort key and offset of these types,
/// as an operator to call. Honors `key.using_op`'s btree operator family when specified, falling
/// back to the default btree opfamily for the key type.
fn in_range_function(env: &CatalogEnv, key: &SortKeyRt, offset: TypeId) -> Result<OpRef> {
    const BTINRANGE_PROC: i16 = 3;
    const BTLESS_STRATEGY: i16 = 1;
    const BTGREATER_STRATEGY: i16 = 5;
    let column = base_type(env, key.ty.oid);
    let offset_oid = base_type(env, offset.oid);
    let btree = IndexMethod::Btree.am_oid();
    let default_family = default_opclass(env, column, IndexMethod::Btree)
        .and_then(|opc| opclass_family(env, opc));
    let explicit_using_op = key.using_op.as_ref().filter(|o| o.op != 0);

    let families: Vec<Oid> = if let Some(op) = explicit_using_op {
        let mut fams = env.families_of(op.op, btree, BTLESS_STRATEGY);
        if fams.is_empty() {
            fams = env.families_of(op.op, btree, BTGREATER_STRATEGY);
        }
        fams
    } else {
        default_family.into_iter().collect()
    };

    for fam in &families {
        let procs = env.family_procs(*fam);
        let found = procs.iter().find(|p| {
            p.procnum == BTINRANGE_PROC
                && (p.lefttype == column || p.lefttype == key.ty.oid)
                && (p.righttype == offset_oid || p.righttype == offset.oid)
        });
        if let Some(amproc) = found {
            if amproc.proc >= FIRST_NORMAL_OID {
                if let Some(f) = env.snapshot().function(amproc.proc) {
                    let volatility = match f.volatility {
                        pgarbor_catalog::model::FuncVolatility::Immutable => Volatility::Immutable,
                        pgarbor_catalog::model::FuncVolatility::Stable => Volatility::Stable,
                        pgarbor_catalog::model::FuncVolatility::Volatile => Volatility::Volatile,
                    };
                    return Ok(OpRef {
                        op: 0,
                        proc: amproc.proc,
                        name: f.name.clone(),
                        volatility,
                        strict: f.strict,
                        collation: key.collation,
                    });
                }
            } else if let Some(proc) = pgarbor_types::catalog_data::PROCS
                .iter()
                .chain(pgarbor_types::catalog_data::PGARBOR_PROCS)
                .find(|p| p.oid == amproc.proc)
            {
                return Ok(OpRef {
                    op: 0,
                    proc: proc.oid,
                    name: proc.name.to_string(),
                    volatility: proc.volatility,
                    strict: true,
                    collation: key.collation,
                });
            }
        }
    }

    if let Some(op) = explicit_using_op
        && (op.op >= FIRST_NORMAL_OID || default_family.is_none_or(|df| !families.contains(&df)))
    {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "RANGE with offset PRECEDING/FOLLOWING is not supported for this operator family",
        ));
    }

    let found = procs_named("in_range").find(|p| p.arg_types.first() == Some(&column) && p.arg_types.get(2) == Some(&offset.oid));
    let proc = found.ok_or_else(|| PgError::internal("no in_range support function for the frame offset"))?;
    Ok(OpRef { op: 0, proc: proc.oid, name: proc.name.to_string(), volatility: proc.volatility, strict: true, collation: key.collation })
}

fn offset_error(is_start: bool, state: SqlState, what: &str) -> PgError {
    let side = if is_start { "starting" } else { "ending" };
    PgError::new(state, format!("frame {side} offset {what}"))
}

/// Validate one evaluated frame offset (PG `calculate_frame_offsets`). A negative RANGE offset is found by the
/// `in_range` function, if it comes to call it.
fn check_offset(v: &Datum, range: bool, is_start: bool) -> Result<()> {
    if v.is_null() {
        return Err(offset_error(is_start, SqlState::NULL_VALUE_NOT_ALLOWED, "must not be null"));
    }
    if range {
        return Ok(());
    }
    match v.as_i64() {
        Some(x) if x < 0 => Err(offset_error(is_start, INVALID_PRECEDING_OR_FOLLOWING_SIZE, "must not be negative")),
        Some(_) => Ok(()),
        None => Err(PgError::internal("window ROWS/GROUPS frame offset is not int8")),
    }
}

/// The integer value of a validated ROWS/GROUPS offset.
fn int_offset(d: &Datum) -> Result<i128> {
    match d.as_i64() {
        Some(x) => Ok(x as i128),
        None => Err(PgError::internal("window ROWS/GROUPS frame offset is not int8")),
    }
}

/// Smallest index in `0..len` for which `pred` is false, assuming `pred` is true on a prefix.
fn partition_point(len: usize, mut pred: impl FnMut(usize) -> Result<bool>) -> Result<usize> {
    let (mut lo, mut hi) = (0usize, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid)? {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// ROWS bound position (row index; start inclusive, end exclusive), clamped to `[0, len]`.
fn rows_pos(b: &Bd, i: usize, len: usize, is_start: bool) -> Result<usize> {
    let (ii, ll) = (i as i128, len as i128);
    let v = match b {
        Bd::UnPre => 0,
        Bd::UnFol => ll,
        Bd::Cur => {
            if is_start {
                ii
            } else {
                ii + 1
            }
        }
        Bd::Pre(d, _) => {
            let n = int_offset(d)?;
            if is_start {
                ii - n
            } else {
                ii - n + 1
            }
        }
        Bd::Fol(d, _) => {
            let n = int_offset(d)?;
            if is_start {
                ii + n
            } else {
                ii + n + 1
            }
        }
    };
    Ok(v.clamp(0, ll) as usize)
}

/// GROUPS bound position: offsets count whole peer groups (start inclusive, end exclusive).
fn groups_pos(b: &Bd, i: usize, len: usize, peers: &Peers, is_start: bool) -> Result<usize> {
    let g = peers.group_of[i];
    let ng = peers.groups.len();
    let pick = |gi: usize| {
        if is_start {
            peers.groups[gi].0
        } else {
            peers.groups[gi].1
        }
    };
    Ok(match b {
        Bd::UnPre => 0,
        Bd::UnFol => len,
        Bd::Cur => pick(g),
        Bd::Pre(d, _) => {
            let n = int_offset(d)?;
            if n > g as i128 {
                0
            } else {
                pick(g - n as usize)
            }
        }
        Bd::Fol(d, _) => {
            let t = g as i128 + int_offset(d)?;
            if t >= ng as i128 {
                len
            } else {
                pick(t as usize)
            }
        }
    })
}

/// RANGE bound position. `CURRENT ROW` and NULL current keys use the peer group; with an offset the sort column's
/// `in_range` function tells which rows are inside (PG `update_frameheadpos`, `update_frametailpos`).
fn range_pos(
    ex: &mut Executor,
    key: Option<&SortKeyRt>,
    key_vals: &[Vec<Datum>],
    peers: &Peers,
    i: usize,
    b: &Bd,
    is_start: bool,
) -> Result<usize> {
    let len = key_vals.len();
    let (off, off_ty, preceding) = match b {
        Bd::UnPre => return Ok(0),
        Bd::UnFol => return Ok(len),
        Bd::Cur => return Ok(if is_start { peers.start(i) } else { peers.end(i) }),
        Bd::Pre(d, t) => (d, *t, true),
        Bd::Fol(d, t) => (d, *t, false),
    };
    let key = key.ok_or_else(|| PgError::internal("RANGE frame offset without ORDER BY"))?;
    let key_of = |j: usize| key_vals[j].first().ok_or_else(|| PgError::internal("window ORDER BY key missing"));
    let current = key_of(i)?;
    if current.is_null() {
        return Ok(if is_start { peers.start(i) } else { peers.end(i) });
    }
    let in_range = in_range_function(&ex.se().env, key, off_ty)?;
    // A descending order turns both the arithmetic and the comparison around.
    let sub = Datum::Bool(preceding != key.descending);
    let less = Datum::Bool(is_start == key.descending);
    let types = [key.ty, key.ty, off_ty, TypeId::BOOL, TypeId::BOOL];
    partition_point(len, |j| {
        let value = key_of(j)?;
        if value.is_null() {
            // NULLs lie before or after all other rows; the current row is one of those.
            return Ok(key.nulls_first);
        }
        let args = [value.clone(), current.clone(), off.clone(), sub.clone(), less.clone()];
        let inside = call_operator(ex, &in_range, &args, &types, TypeId::BOOL)?.as_bool() == Some(true);
        Ok(inside != is_start)
    })
}

/// Evaluate one frame bound (its offset reads no columns).
fn eval_bound(ex: &mut Executor, range: bool, fb: &FrameBound, is_start: bool) -> Result<Bd> {
    Ok(match fb {
        FrameBound::UnboundedPreceding => Bd::UnPre,
        FrameBound::CurrentRow => Bd::Cur,
        FrameBound::UnboundedFollowing => Bd::UnFol,
        FrameBound::Preceding(e) => {
            let v = eval(ex, e, &[])?;
            check_offset(&v, range, is_start)?;
            Bd::Pre(v, e.ty)
        }
        FrameBound::Following(e) => {
            let v = eval(ex, e, &[])?;
            check_offset(&v, range, is_start)?;
            Bd::Fol(v, e.ty)
        }
    })
}

/// Build the frame of row `i` from its resolved positions and the EXCLUDE clause.
fn frame_from_positions(i: usize, start: usize, end: usize, exclusion: FrameExclusion, peers: &Peers) -> WinFrame {
    let end = end.max(start);
    let mut excluded = Vec::new();
    match exclusion {
        FrameExclusion::NoOthers => {}
        FrameExclusion::CurrentRow => {
            if i >= start && i < end {
                excluded.push(i);
            }
        }
        FrameExclusion::Group | FrameExclusion::Ties => {
            let ps = peers.start(i).max(start);
            let pe = peers.end(i).min(end);
            for x in ps..pe {
                if x == i && matches!(exclusion, FrameExclusion::Ties) {
                    continue;
                }
                excluded.push(x);
            }
        }
    }
    WinFrame { start, end, excluded }
}

/// The frame of row `i` (module docs, step 3) for the evaluated start and end `bounds`.
fn compute_frame(ex: &mut Executor, spec: &WinSpec, (sb, eb): &(Bd, Bd), key_vals: &[Vec<Datum>], peers: &Peers, i: usize) -> Result<WinFrame> {
    let len = key_vals.len();
    let (s, e) = match spec.frame.units {
        FrameUnits::Rows => (rows_pos(sb, i, len, true)?, rows_pos(eb, i, len, false)?),
        FrameUnits::Groups => (groups_pos(sb, i, len, peers, true)?, groups_pos(eb, i, len, peers, false)?),
        FrameUnits::Range => {
            let key = spec.order_keys.first();
            let s = range_pos(ex, key, key_vals, peers, i, sb, true)?;
            let e = range_pos(ex, key, key_vals, peers, i, eb, false)?;
            (s, e)
        }
    };
    Ok(frame_from_positions(i, s, e, spec.frame.exclusion, peers))
}

/// True when the two evaluated key vectors are equal under `IS NOT DISTINCT FROM`.
pub(crate) fn same_keys(env: &dyn TypeEnv, types: &[(TypeId, Oid)], a: &[Datum], b: &[Datum]) -> Result<bool> {
    for (((ty, collation), x), y) in types.iter().zip(a.iter()).zip(b.iter()) {
        if !with_collation(env, *collation, |env| not_distinct(env, *ty, x, y))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Peer groups from the ORDER BY key vectors (no ORDER BY: one group for the whole partition).
fn compute_peers(env: &dyn TypeEnv, types: &[(TypeId, Oid)], vals: &[Vec<Datum>]) -> Result<Peers> {
    let n = vals.len();
    let mut group_of = vec![0usize; n];
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut j = 0usize;
    while j < n {
        let mut k = j + 1;
        while k < n && same_keys(env, types, &vals[j], &vals[k])? {
            k += 1;
        }
        let g = groups.len();
        groups.push((j, k));
        for slot in group_of.iter_mut().take(k).skip(j) {
            *slot = g;
        }
        j = k;
    }
    Ok(Peers { group_of, groups })
}

/// Evaluate the filter and the arguments of one window aggregate for one row.
/// `None` = the FILTER rejected the row; `Some(vec![])` for `count(*)`.
fn row_args(ex: &mut Executor, call: &WindowCall, row: &Row) -> Result<Option<Vec<Datum>>> {
    if !eval_opt_qual(ex, &call.filter, row)? {
        return Ok(None);
    }
    let mut args = if call.star { Vec::new() } else { eval_exprs(ex, &call.args, row)? };
    if call.result_type.oid == pgarbor_types::oids::RECORD {
        crate::record_check::name_record_inputs(ex.cx, &call.args, &mut args)?;
    }
    if let Some(layout) = crate::json_casts::builder(&call.name).filter(|_| call.func < pgarbor_common::ids::FIRST_NORMAL_OID)
        && let Cow::Owned(converted) = crate::json_casts::convert_args(ex.cx, layout, &args, &call.arg_types)? {
            args = converted;
        }
    Ok(Some(args))
}

fn call_arg_values(ex: &mut Executor, call: &WindowCall, rows: &[Row]) -> Result<Vec<Option<Vec<Datum>>>> {
    let mut out = Vec::with_capacity(rows.len());
    let mut counter = 0u32;
    for row in rows {
        ex.tick(&mut counter)?;
        out.push(row_args(ex, call, row)?);
    }
    Ok(out)
}

/// PG `contain_volatile_functions || contain_subplans` over the arguments and FILTER of a window
/// aggregate. Such input is evaluated again each time a row enters a frame state, and no inverse
/// function is used (nodeWindowAgg.c `initialize_peragg`). An init plan is a parameter to PG.
fn volatile_input(ex: &Executor, call: &WindowCall) -> Result<bool> {
    for e in call.args.iter().chain(&call.filter) {
        let e = e.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            Ok(match &x.kind {
                ExprKind::SubPlan(s) if ex.rt.subplans.get(s.plan_id as usize).is_some_and(|p| p.is_initplan) => {
                    BoundExpr::null(x.ty)
                }
                _ => x,
            })
        })?;
        if e.volatility() == Volatility::Volatile {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The arguments of the rows of a partition, as one window aggregate reads them.
pub(crate) struct WindowInput<'a> {
    call: &'a WindowCall,
    rows: &'a [Row],
    /// Evaluated once per row. `None` for volatile input, which is evaluated on each read.
    values: Option<Vec<Option<Vec<Datum>>>>,
}

impl WindowInput<'_> {
    /// Arguments of `row`; `None` when the FILTER rejects it.
    pub(crate) fn args(&self, ex: &mut Executor, row: usize) -> Result<Option<Cow<'_, [Datum]>>> {
        match &self.values {
            Some(values) => Ok(values[row].as_deref().map(Cow::Borrowed)),
            None => Ok(row_args(ex, self.call, &self.rows[row])?.map(Cow::Owned)),
        }
    }
}

fn agg_spec(call: &WindowCall) -> AggSpec {
    AggSpec {
        agg_oid: call.func,
        arg_types: call.arg_types.clone(),
        result_type: call.result_type,
        direct_args: Vec::new(),
        sort_orders: Vec::new(),
    }
}

/// A built-in aggregate over volatile input: no `retract`, so a frame whose head moved (and every
/// frame of a clause with EXCLUDE) is read again from its rows.
fn volatile_agg_column(
    ex: &mut Executor,
    input: &WindowInput,
    excludes: bool,
    frames: &[WinFrame],
) -> Result<Vec<Datum>> {
    let call = input.call;
    let spec = agg_spec(call);
    let collation = call.args.first().map_or(0, |a| a.collation);
    let mut out = Vec::with_capacity(frames.len());
    let mut st: Option<Box<dyn AggState>> = None;
    // The state covers `[lo, hi)`.
    let (mut lo, mut hi) = (0usize, 0usize);
    let mut counter = 0u32;
    for f in frames {
        if excludes || f.start != lo || f.end < hi {
            st = None;
        }
        if st.is_none() {
            st = Some(with_collated_ctx(&*ex.cx, collation, &call.arg_types, call.result_type, |ctx| make_aggregate(&spec, ctx))?);
            (lo, hi) = (f.start, f.start);
        }
        let state = st.as_mut().ok_or_else(|| PgError::internal("window aggregate state missing"))?;
        for row in hi..f.end {
            ex.tick(&mut counter)?;
            if f.excluded.binary_search(&row).is_err()
                && let Some(a) = input.args(ex, row)? {
                    with_collated_ctx(&*ex.cx, collation, &call.arg_types, call.result_type, |ctx| state.transition(&a, ctx))?;
                }
        }
        hi = hi.max(f.end);
        out.push(with_collated_ctx(&*ex.cx, collation, &call.arg_types, call.result_type, |ctx| state.finalize(ctx))?);
    }
    Ok(out)
}

/// Result of an aggregate window function for every row (inside the call's `FuncCtx`).
fn agg_column(ex: &Executor, call: &WindowCall, vals: &[Option<Vec<Datum>>], frames: &[WinFrame]) -> Result<Vec<Datum>> {
    let spec = agg_spec(call);
    let collation = call.args.first().map_or(0, |a| a.collation);
    with_collated_ctx(&*ex.cx, collation, &call.arg_types, call.result_type, |ctx| agg_inner(ctx, &spec, vals, frames))
}

/// Aggregate over each frame. The state covers `[lo, hi)` of the partition; a frame that moves forward
/// feeds only the new rows, and rows leaving the front (or EXCLUDEd rows) are removed with `retract`.
/// When `retract` reports no inverse, the state is rebuilt from scratch for that frame.
fn agg_inner(ctx: &FuncCtx, spec: &AggSpec, vals: &[Option<Vec<Datum>>], frames: &[WinFrame]) -> Result<Vec<Datum>> {
    let mut out: Vec<Datum> = Vec::with_capacity(frames.len());
    let mut st: Option<Box<dyn AggState>> = None;
    let (mut lo, mut hi) = (0usize, 0usize);
    for f in frames {
        let mut ok = false;
        if let Some(state) = st.as_mut()
            && f.start >= lo && f.start <= hi && f.end >= hi {
                ok = true;
                for a in vals[lo..f.start].iter().flatten() {
                    if !state.retract(a, ctx)? {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    for a in vals[hi..f.end].iter().flatten() {
                        state.transition(a, ctx)?;
                    }
                }
            }
        if !ok {
            let mut state = make_aggregate(spec, ctx)?;
            for a in vals[f.start..f.end].iter().flatten() {
                state.transition(a, ctx)?;
            }
            st = Some(state);
        }
        lo = f.start;
        hi = f.end;

        let state = st.as_mut().ok_or_else(|| PgError::internal("window aggregate state missing"))?;
        let value = if f.excluded.is_empty() {
            Some(state.finalize(ctx)?)
        } else {
            let mut all = true;
            for &x in &f.excluded {
                if let Some(a) = &vals[x]
                    && !state.retract(a, ctx)? {
                        all = false;
                        break;
                    }
            }
            if all {
                let v = state.finalize(ctx)?;
                for &x in &f.excluded {
                    if let Some(a) = &vals[x] {
                        state.transition(a, ctx)?;
                    }
                }
                Some(v)
            } else {
                None
            }
        };
        match value {
            Some(v) => out.push(v),
            None => {
                // The state may be half-retracted: drop it and recompute this frame from its rows.
                st = None;
                let mut fresh = make_aggregate(spec, ctx)?;
                for x in f.indexes() {
                    if let Some(a) = &vals[x] {
                        fresh.transition(a, ctx)?;
                    }
                }
                out.push(fresh.finalize(ctx)?);
            }
        }
    }
    Ok(out)
}

/// Compute all window results of one partition and return the rows with the results appended.
fn process_partition(
    ex: &mut Executor,
    spec: &WinSpec,
    bounds: &(Bd, Bd),
    rows: Vec<Row>,
    store: Option<&(SharedStore, WindowReads)>,
) -> Result<Vec<Row>> {
    let n = rows.len();
    let mut key_vals: Vec<Vec<Datum>> = Vec::with_capacity(n);
    for row in &rows {
        key_vals.push(eval_keys(ex, &spec.order_keys, row)?);
    }
    let order_types: Vec<(TypeId, Oid)> = spec.order_keys.iter().map(|k| (k.ty, k.collation)).collect();
    let peers = {
        let env: &dyn TypeEnv = &ex.se().env;
        compute_peers(env, &order_types, &key_vals)?
    };
    let mut peer_start = Vec::with_capacity(n);
    let mut peer_end = Vec::with_capacity(n);
    for i in 0..n {
        peer_start.push(peers.start(i));
        peer_end.push(peers.end(i));
    }
    let part = WinPartition { rows, peer_start, peer_end };

    let mut frames: Vec<WinFrame> = Vec::with_capacity(n);
    let mut counter = 0u32;
    for i in 0..n {
        ex.tick(&mut counter)?;
        frames.push(compute_frame(ex, spec, bounds, &key_vals, &peers, i)?);
    }

    if let Some((store, reads)) = store {
        store.borrow_mut().open();
        store.borrow_mut().window_partition(ex.cx, reads, &part.rows, &frames, &part.peer_end);
    }

    let mut cols: Vec<Vec<Datum>> = Vec::with_capacity(spec.funcs.len());
    for call in &spec.funcs {
        if call.is_agg {
            let volatile = volatile_input(ex, call)?;
            let values = if volatile { None } else { Some(call_arg_values(ex, call, &part.rows)?) };
            let input = WindowInput { call, rows: &part.rows, values };
            let excludes = spec.frame.exclusion != FrameExclusion::NoOthers;
            cols.push(if builtin_aggregate(call.func).is_some() {
                match &input.values {
                    Some(values) => agg_column(ex, call, values, &frames)?,
                    None => volatile_agg_column(ex, &input, excludes, &frames)?,
                }
            } else {
                let head_moves = !volatile && !matches!(spec.frame.start, FrameBound::UnboundedPreceding);
                let peers_share_result =
                    matches!(spec.frame.end, FrameBound::CurrentRow | FrameBound::UnboundedFollowing) && !excludes;
                let restarts = volatile && excludes;
                user_window_aggregate(ex, call, head_moves, peers_share_result, restarts, &input, &frames)?
            });
        } else if call.name == "ntile" {
            cols.push(ntile_column(ex, call, &part)?);
        } else if is_pure_window_function(&call.name) {
            let mut col = Vec::with_capacity(n);
            for (i, frame) in frames.iter().enumerate().take(n) {
                ex.tick(&mut counter)?;
                col.push(eval_window_func(ex, call, &part, i, frame)?);
            }
            cols.push(col);
        } else {
            return Err(PgError::internal(format!("unsupported window function {}", call.name)));
        }
    }

    let WinPartition { rows, .. } = part;
    let mut out = rows;
    for col in cols {
        for (row, v) in out.iter_mut().zip(col) {
            row.push(v);
        }
    }
    Ok(out)
}

/// What the rows of the current partition are still good for (PG `WindowAggStatus`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Run,
    /// The run condition has ended, below the topmost window: the rows go on with NULL results.
    Pass,
    /// The run condition has ended in the topmost window: the rest of the partition is read and dropped.
    Discard,
}

/// The run condition of a window and what it does when it ends.
struct Gate {
    run_condition: Option<BoundExpr>,
    filter: Option<BoundExpr>,
    top: bool,
    status: Status,
}

impl Gate {
    /// The row to return for `row`, which ends with `funcs` results; `None` to return none. Without a
    /// partition the topmost window has then returned its last row, and says so in `done`.
    fn admit(&mut self, ex: &mut Executor, mut row: Row, funcs: usize, partitioned: bool, done: &mut bool) -> Result<Option<Row>> {
        if *done || self.status == Status::Discard {
            return Ok(None);
        }
        if self.status == Status::Run && !eval_opt_qual(ex, &self.run_condition, &row)? {
            if !self.top {
                self.status = Status::Pass;
            } else if partitioned {
                self.status = Status::Discard;
                return Ok(None);
            } else {
                *done = true;
                return Ok(None);
            }
        }
        if self.status == Status::Pass {
            row.truncate(row.len().saturating_sub(funcs));
            row.extend(std::iter::repeat_with(|| Datum::Null).take(funcs));
        }
        Ok(eval_opt_qual(ex, &self.filter, &row)?.then_some(row))
    }
}

/// A function whose result for a row needs nothing of the rows after its peers.
#[derive(Clone, Copy)]
enum Running {
    RowNumber,
    Rank,
    DenseRank,
    /// `count` over the frame that starts with the partition and ends with the current row, or with its
    /// last peer.
    Count,
}

fn running(spec: &WinSpec, call: &WindowCall) -> Option<Running> {
    if !call.is_agg {
        return match call.name.as_str() {
            "row_number" => Some(Running::RowNumber),
            "rank" => Some(Running::Rank),
            "dense_rank" => Some(Running::DenseRank),
            _ => None,
        };
    }
    let frame = &spec.frame;
    let grows = matches!(frame.start, FrameBound::UnboundedPreceding)
        && matches!(frame.end, FrameBound::CurrentRow)
        && frame.exclusion == FrameExclusion::NoOthers;
    (matches!(call.func, 2147 | 2803) && builtin_aggregate(call.func).is_some() && grows).then_some(Running::Count)
}

/// A partition computed as it is read, so that a run condition ends the scan and not only the output.
struct Stream {
    funcs: Vec<Running>,
    /// Whether a result depends on the peers after its row, which are then read first.
    peers_first: bool,
    key: Option<Vec<Datum>>,
    order: Option<Vec<Datum>>,
    /// Rows of the partition so far, the rank of the last one, and its dense rank.
    rows: i64,
    rank: i64,
    dense_rank: i64,
    counts: Vec<i64>,
    /// A row read ahead, with its partition and ORDER BY values.
    ahead: Option<(Row, Vec<Datum>, Vec<Datum>)>,
    ticks: u32,
}

impl Stream {
    fn new(spec: &WinSpec) -> Option<Stream> {
        let funcs: Vec<Running> = spec.funcs.iter().map(|call| running(spec, call)).collect::<Option<_>>()?;
        let peers_first = !matches!(spec.frame.units, FrameUnits::Rows) && funcs.iter().any(|f| matches!(f, Running::Count));
        let counts = vec![0; funcs.len()];
        Some(Stream { funcs, peers_first, key: None, order: None, rows: 0, rank: 0, dense_rank: 0, counts, ahead: None, ticks: 0 })
    }

    fn reset(&mut self) {
        (self.key, self.order, self.ahead) = (None, None, None);
        (self.rows, self.rank, self.dense_rank) = (0, 0, 0);
        self.counts.fill(0);
    }
}

type KeyedRow = (Row, Vec<Datum>, Vec<Datum>);

fn read_keyed(ex: &mut Executor, spec: &WinSpec, input: &mut dyn RowSource) -> Result<Option<KeyedRow>> {
    let Some(row) = input.next(ex)? else { return Ok(None) };
    let key = eval_exprs(ex, &spec.partition_by, &row)?;
    let order = eval_keys(ex, &spec.order_keys, &row)?;
    Ok(Some((row, key, order)))
}

/// WindowAgg operator: buffers one partition at a time (input is sorted by the partition keys).
struct WindowAggOp {
    spec: WinSpec,
    input: Box<dyn RowSource>,
    /// The frame's start and end with their offsets, evaluated when the scan starts.
    bounds: Option<(Bd, Bd)>,
    /// First row of the next partition, read ahead, with its partition key values.
    pending: Option<(Row, Vec<Datum>)>,
    input_done: bool,
    done: bool,
    out: VecDeque<Row>,
    /// Spilled output rows for a partition that exceeded `work_mem`.
    out_spilled: Option<SpillRunReader>,
    /// Disk-usage, `temp_file_limit`, `log_temp_files`, and single-FD arena for spilled partitions.
    spill_disk: SpillDiskUsage,
    /// With statistics: what it takes for the rows of a partition.
    store: Option<(SharedStore, WindowReads)>,
    gate: Gate,
    /// Set where a run condition can end the scan of a partition early.
    stream: Option<Stream>,
}

/// Read buffer for one window partition that spills to temp storage when exceeding `work_mem`.
struct PartitionSpool {
    rows: Vec<Row>,
    writer: Option<SpillRunWriter>,
    bytes: usize,
    allowed_mem: usize,
}

impl PartitionSpool {
    fn new(allowed_mem: usize) -> Self {
        Self { rows: Vec::new(), writer: None, bytes: 0, allowed_mem }
    }

    fn is_empty(&self) -> bool {
        self.writer.is_none() && self.rows.is_empty()
    }

    fn push(&mut self, disk: &SpillDiskUsage, row: Row) -> Result<()> {
        if let Some(w) = &mut self.writer {
            w.push(&row)?;
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(estimate_row_bytes(&row));
        self.rows.push(row);
        if cfg!(not(target_arch = "wasm32")) && self.bytes > self.allowed_mem && self.rows.len() > 1 {
            let mut w = SpillRunWriter::create(disk.clone(), false)?;
            for r in self.rows.drain(..) {
                w.push(&r)?;
            }
            self.writer = Some(w);
        }
        Ok(())
    }

    fn into_rows(self) -> Result<(Vec<Row>, bool)> {
        match self.writer {
            None => Ok((self.rows, false)),
            Some(w) => {
                let mut reader = w.finish()?;
                let mut rows = Vec::new();
                while let Some(r) = reader.next()? {
                    rows.push(r);
                }
                Ok((rows, true))
            }
        }
    }
}

impl WindowAggOp {
    /// Read the next partition from the input and compute its output rows into `out` (or `out_spilled`).
    fn fill(&mut self, ex: &mut Executor) -> Result<()> {
        let bounds = match self.bounds.take() {
            Some(bounds) => bounds,
            None => {
                let frame = &self.spec.frame;
                let range = matches!(frame.units, FrameUnits::Range);
                (eval_bound(ex, range, &frame.start, true)?, eval_bound(ex, range, &frame.end, false)?)
            }
        };
        let bounds = self.bounds.insert(bounds);
        self.spill_disk.configure_from_context(ex.cx);
        let allowed_mem = work_mem(ex.cx).max(64 << 10);
        let mut spool = PartitionSpool::new(allowed_mem);
        let mut key: Vec<Datum> = Vec::new();
        if let Some((row, k)) = self.pending.take() {
            spool.push(&self.spill_disk, row)?;
            key = k;
        }
        while !self.input_done {
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => {
                    self.input_done = true;
                    break;
                }
            };
            let k = eval_exprs(ex, &self.spec.partition_by, &row)?;
            if spool.is_empty() {
                key = k;
                spool.push(&self.spill_disk, row)?;
                continue;
            }
            let same = {
                let env: &dyn TypeEnv = &ex.se().env;
                same_keys(env, &self.spec.part_types, &key, &k)?
            };
            if same {
                spool.push(&self.spill_disk, row)?;
            } else {
                self.pending = Some((row, k));
                break;
            }
        }
        if spool.is_empty() {
            self.done = true;
            return Ok(());
        }
        let (rows, spilled) = spool.into_rows()?;
        if spilled {
            self.spill_disk.flush_logs(ex.cx.se.services);
        }
        let produced = process_partition(ex, &self.spec, bounds, rows, self.store.as_ref())?;
        self.gate.status = Status::Run;
        let partitioned = !self.spec.partition_by.is_empty();
        if spilled {
            let mut out_writer = SpillRunWriter::create(self.spill_disk.clone(), false)?;
            for row in produced {
                if let Some(kept) = self.gate.admit(ex, row, self.spec.funcs.len(), partitioned, &mut self.done)? {
                    out_writer.push(&kept)?;
                }
            }
            self.out_spilled = Some(out_writer.finish()?);
        } else {
            for row in produced {
                let kept = self.gate.admit(ex, row, self.spec.funcs.len(), partitioned, &mut self.done)?;
                self.out.extend(kept);
            }
        }
        Ok(())
    }

    /// Read the next rows of `stream`, one or one group of peers, into `out`.
    fn advance(&mut self, ex: &mut Executor, stream: &mut Stream) -> Result<()> {
        let next = match stream.ahead.take() {
            Some(next) => Some(next),
            None if self.input_done => None,
            None => read_keyed(ex, &self.spec, self.input.as_mut())?,
        };
        let Some((row, key, order)) = next else {
            self.done = true;
            return Ok(());
        };
        let new_partition = match &stream.key {
            Some(last) => {
                let env: &dyn TypeEnv = &ex.se().env;
                !same_keys(env, &self.spec.part_types, last, &key)?
            }
            None => true,
        };
        ex.tick(&mut stream.ticks)?;
        if new_partition {
            stream.reset();
            self.gate.status = Status::Run;
        }
        if self.gate.status == Status::Discard {
            return Ok(());
        }
        let order_types: Vec<(TypeId, Oid)> = self.spec.order_keys.iter().map(|k| (k.ty, k.collation)).collect();
        let new_peers = match &stream.order {
            Some(last) => {
                let env: &dyn TypeEnv = &ex.se().env;
                !same_keys(env, &order_types, last, &order)?
            }
            None => true,
        };
        let mut group = vec![row];
        while stream.peers_first && !self.input_done {
            ex.tick(&mut stream.ticks)?;
            let Some((row, next_key, next_order)) = read_keyed(ex, &self.spec, self.input.as_mut())? else {
                self.input_done = true;
                break;
            };
            let peer = {
                let env: &dyn TypeEnv = &ex.se().env;
                same_keys(env, &self.spec.part_types, &key, &next_key)? && same_keys(env, &order_types, &order, &next_order)?
            };
            if !peer {
                stream.ahead = Some((row, next_key, next_order));
                break;
            }
            group.push(row);
        }
        if new_peers {
            stream.rank = stream.rows + 1;
            stream.dense_rank += 1;
        }
        stream.key = Some(key);
        stream.order = Some(order);
        if self.gate.status == Status::Run {
            for row in &group {
                for ((func, call), count) in stream.funcs.iter().zip(&self.spec.funcs).zip(&mut stream.counts) {
                    if !matches!(func, Running::Count) {
                        continue;
                    }
                    let args = row_args(ex, call, row)?;
                    if args.is_some_and(|args| !args.iter().any(|a| matches!(a, Datum::Null))) {
                        *count += 1;
                    }
                }
            }
        }
        let partitioned = !self.spec.partition_by.is_empty();
        for mut row in group {
            stream.rows += 1;
            row.extend(stream.funcs.iter().zip(&stream.counts).map(|(func, count)| {
                Datum::Int8(match func {
                    Running::RowNumber => stream.rows,
                    Running::Rank => stream.rank,
                    Running::DenseRank => stream.dense_rank,
                    Running::Count => *count,
                })
            }));
            let kept = self.gate.admit(ex, row, stream.funcs.len(), partitioned, &mut self.done)?;
            self.out.extend(kept);
        }
        Ok(())
    }
}

impl RowSource for WindowAggOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.out.pop_front() {
                return Ok(Some(row));
            }
            if let Some(reader) = self.out_spilled.as_mut() {
                match reader.next()? {
                    Some(row) => return Ok(Some(row)),
                    None => {
                        self.out_spilled = None;
                        self.spill_disk.flush_logs(ex.cx.se.services);
                    }
                }
            }
            if self.done {
                return Ok(None);
            }
            match self.stream.take() {
                Some(mut stream) => {
                    let advanced = self.advance(ex, &mut stream);
                    self.stream = Some(stream);
                    advanced?;
                }
                None => self.fill(ex)?,
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)?;
        self.bounds = None;
        self.pending = None;
        self.input_done = false;
        self.done = false;
        self.out.clear();
        self.out_spilled = None;
        self.spill_disk.flush_logs(ex.cx.se.services);
        self.spill_disk = SpillDiskUsage::new();
        self.gate.status = Status::Run;
        if let Some(stream) = &mut self.stream {
            stream.reset();
        }
        Ok(())
    }
}

pub fn build_window_agg(node: &PlanNode, n: &WindowAggNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let mut funcs = n.funcs.clone();
    for call in &mut funcs {
        // A function created over one of the built-in window functions is run as that one.
        let declared = b.cx.se.env.snapshot().function(call.func).filter(|f| !call.is_agg && f.oid >= FIRST_NORMAL_OID);
        match declared {
            Some(function) => {
                crate::perm::require_function_privilege(&b.cx.se, function)?;
                call.name = function.body.strip_prefix("window_").unwrap_or(&function.body).to_string();
            }
            None => crate::perm::require_builtin_privilege(&b.cx.se, call.func)?,
        }
    }
    let store = b.store(n.input.out_types()).map(|s| (s, WindowReads::new(&n.frame, &funcs, !n.order_by.is_empty())));
    let input = b.child(&n.input)?;
    let spec = WinSpec {
        partition_by: n.partition_by.clone(),
        part_types: n.partition_by.iter().map(|e| (e.ty, e.collation)).collect(),
        order_keys: n.order_by.iter().map(SortKeyRt::from_spec).collect(),
        frame: n.frame.clone(),
        funcs,
    };
    let gate = Gate { run_condition: n.run_condition.clone(), filter: n.filter.clone(), top: n.top, status: Status::Run };
    let stream = gate.run_condition.as_ref().and_then(|_| Stream::new(&spec));
    let out = VecDeque::new();
    Ok(Box::new(WindowAggOp {
        spec,
        input,
        bounds: None,
        pending: None,
        input_done: false,
        done: false,
        out,
        out_spilled: None,
        spill_disk: SpillDiskUsage::new(),
        store,
        gate,
        stream,
    }))
}

#[cfg(test)]
#[path = "node_window_tests.rs"]
mod tests;
