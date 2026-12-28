//! Sub-plan evaluation (lease EXE-09, sonnet). PG references: `executor/nodeSubplan.c`
//! (`ExecSubPlan`, `ExecScanSubPlan`, `ExecHashSubPlan`), plan.rs `SubPlanDef` docs.
//!
//! `eval_subplan(ex, sp, row)` evaluates `ExprKind::SubPlan(sp)` for the evaluating node's input
//! `row`. The runtime form `ex.rt.subplans[sp.plan_id]` (a `SubPlanRt` built by `build::open_plan`)
//! holds the operator tree (take it out while driving it, see the runtime module docs).
//!
//! ## Parameters and caching
//! * `sp.args` are evaluated over `row` (correlation) and pushed as ONE `OuterRef` frame with
//!   `Executor::with_outer` around the whole probe; then `op.rescan(ex, &args)` and `next()` calls.
//! * Uncorrelated sub-plans (`SubPlanRt::is_initplan`): run once, store the result in
//!   `SubPlanRt::cache` (`SubPlanCache`) and reuse it for later probes of the same execution.
//!   Volatile uncorrelated `ANY` and `ALL` sub-plans are re-run for every probe.
//! * A `Row` sub-plan runs once for each row that reads its columns (`Executor::per_row`).
//!
//! ## Result per kind (PG semantics)
//! * `Exists`: TRUE iff the sub-plan yields at least one row (stop after the first row); never NULL.
//! * `Scalar`: the first column of the single row; no rows -> NULL; a second row ->
//!   `error::scalar_subquery_multiple_rows()` (21000).
//! * `Array`: `Datum::Array` of the first column of all rows (empty -> empty array `{}`), element type
//!   from `SubPlanRt::out[0].ty`; NULL elements kept.
//! * `Row`: the single row as `Datum::Record` (no rows -> NULL; more than one row -> 21000).
//! * `Any` (`test op ANY (subquery)`, also `IN`): evaluate the left operand `sp.test` (a `Row` for
//!   multi-column tests) over `row`; compare it with every sub-plan row (`row_matches`); result: TRUE on the
//!   first TRUE row; else NULL if any row result or the test value produced NULL; else FALSE. No
//!   rows -> FALSE regardless of the test value. With `sp.use_hash` (uncorrelated
//!   equality IN): build once the sets of `keycodec::encode_key` rows of the sub-plan
//!   (`SubPlanCache::Hashed`, rows with a NULL kept apart); probe: found -> TRUE; not found -> NULL if a
//!   row differs from the test only by NULLs, else FALSE. (The test value and set values are coerced to
//!   the same type by the binder, so equal values have equal keys.)
//! * `All` (`test op ALL (subquery)`): TRUE for no rows; FALSE on the first FALSE row; NULL if no FALSE
//!   but a NULL occurred; else TRUE.
//! A sub-plan that errors aborts the statement; the frame stack and the taken-out operator are
//! restored before returning the error.
use std::rc::Rc;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef, SubLinkKind, SubPlanRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::keycodec::{common_hash_type, encode_key_vec, KeyColumn};
use pgarbor_types::logic::{and3, or3};
use pgarbor_types::{oids, Array, Datum, TypeId};

use crate::error;
use crate::eval;
use crate::eval_call;
use crate::runtime::{EncodedRow, Executor, HashedRows, Row, SubPlanCache};

/// Evaluate a sub-plan reference (module docs).
///
/// Dispatch follows PG `nodeSubplan.c` (`ExecSubPlan` -> `ExecScanSubPlan` / `ExecHashSubPlan`):
/// the correlation arguments are evaluated over `row`, then the kind-specific driver runs the
/// sub-plan inside one `OuterRef` frame.
pub fn eval_subplan(ex: &mut Executor, sp: &SubPlanRef, row: &[Datum]) -> Result<Datum> {
    let idx = sp.plan_id as usize;
    // An InitPlan with parameters (the MIN/MAX lookup inside a correlated sub-query) runs on every evaluation.
    let (volatile, is_initplan) = match ex.rt.subplans.get(idx) {
        Some(s) => (matches!(s.volatility, Volatility::Volatile), s.is_initplan && s.n_params == 0),
        None => return Err(PgError::internal(format!("sub-plan {} is not in the runtime", sp.plan_id))),
    };
    // Uncorrelated sub-plans (PG InitPlan) are executed once per execution. `ANY` and `ALL` are never
    // InitPlans in PostgreSQL: what is volatile runs again for every test.
    let quantified = matches!(sp.kind, SubLinkKind::Any | SubLinkKind::All);
    let cacheable = is_initplan && !(quantified && volatile);

    if sp.kind == SubLinkKind::Row {
        if let Some(compared) = &sp.test {
            return ex.per_row(|ex| eval::eval(ex, compared, row));
        }
        let read = ex.rt.row_reads.as_ref().and_then(|reads| reads.iter().find(|(id, _)| *id == idx));
        if let Some((_, value)) = read {
            return Ok(value.clone());
        }
    }

    let mut args: Vec<Datum> = Vec::with_capacity(sp.args.len());
    for a in &sp.args {
        args.push(eval::eval(ex, a, row)?);
    }

    if sp.kind == SubLinkKind::Row {
        let value = eval_row(ex, idx, args, cacheable)?;
        if let Some(reads) = &mut ex.rt.row_reads {
            reads.push((idx, value.clone()));
        }
        return Ok(value);
    }
    match sp.kind {
        SubLinkKind::Exists => eval_exists(ex, idx, args, cacheable),
        SubLinkKind::Scalar => eval_scalar(ex, idx, args, cacheable),
        SubLinkKind::Row => eval_row(ex, idx, args, cacheable),
        SubLinkKind::Array => eval_array(ex, idx, args, cacheable),
        SubLinkKind::Any => eval_quantified(ex, sp, idx, row, args, cacheable, is_initplan, false),
        SubLinkKind::All => eval_quantified(ex, sp, idx, row, args, cacheable, is_initplan, true),
    }
}

/// Cached result of sub-plan `idx`, if any.
fn get_cache<'x>(ex: &'x Executor, idx: usize) -> Option<&'x SubPlanCache> {
    ex.rt.subplans.get(idx).and_then(|s| s.cache.as_ref())
}

fn set_cache(ex: &mut Executor, idx: usize, c: SubPlanCache) {
    if let Some(s) = ex.rt.subplans.get_mut(idx) {
        s.cache = Some(c);
    }
}

/// Output column types of sub-plan `idx` (empty if unknown).
fn out_types(ex: &Executor, idx: usize) -> Vec<TypeId> {
    ex.rt.subplans.get(idx).map(|s| s.out.iter().map(|c| c.ty).collect::<Vec<TypeId>>()).unwrap_or_default()
}

/// First column of a sub-plan row.
fn first_column(r: &[Datum]) -> Result<Datum> {
    r.first().cloned().ok_or_else(|| PgError::internal("sub-plan row has no columns"))
}

/// Encode one value as a hash key (keycodec: equal SQL values give equal bytes).
fn encode_one(ex: &Executor, col: &KeyColumn, v: &Datum) -> Result<Vec<u8>> {
    encode_key_vec(&ex.se().env, std::slice::from_ref(col), std::slice::from_ref(v))
}

/// Run sub-plan `idx` for one probe (`nodeSubplan.c` `ExecScanSubPlan` loop shape). The operator is
/// taken out of the runtime while it runs, `args` become one `OuterRef` frame, and `visit` returns
/// `Ok(false)` to stop pulling rows. The frame and the operator are restored even on error.
fn drive_subplan<F>(ex: &mut Executor, idx: usize, args: Vec<Datum>, mut visit: F) -> Result<()>
where
    F: FnMut(&mut Executor, Row) -> Result<bool>,
{
    let mut op = match ex.rt.subplans.get_mut(idx).and_then(|s| s.op.take()) {
        Some(op) => op,
        None => return Err(PgError::internal("sub-plan operator is unavailable (re-entrant probe?)")),
    };
    let frame = Rc::new(args);
    // The rows of the sub-plan are not the row around it: what was read for that one stays outside.
    let reads = ex.rt.row_reads.take();
    let r = ex.with_outer(Rc::clone(&frame), |ex| {
        op.rescan(ex, frame.as_slice())?;
        while let Some(row) = op.next(ex)? {
            if !visit(ex, row)? {
                break;
            }
        }
        Ok(())
    });
    ex.rt.row_reads = reads;
    if let Some(slot) = ex.rt.subplans.get_mut(idx) {
        slot.op = Some(op);
    }
    r
}

/// `EXISTS`: TRUE iff at least one row; stops after the first row (`nodeSubplan.c` EXISTS_SUBLINK).
fn eval_exists(ex: &mut Executor, idx: usize, args: Vec<Datum>, cacheable: bool) -> Result<Datum> {
    if cacheable {
        if let Some(SubPlanCache::Exists(b)) = get_cache(ex, idx) {
            return Ok(Datum::Bool(*b));
        }
    }
    let mut found = false;
    drive_subplan(ex, idx, args, |_ex, _row| {
        found = true;
        Ok(false)
    })?;
    if cacheable {
        set_cache(ex, idx, SubPlanCache::Exists(found));
    }
    Ok(Datum::Bool(found))
}

/// Scalar subquery: first column of the single row; no rows -> NULL; a second row -> 21000.
fn eval_scalar(ex: &mut Executor, idx: usize, args: Vec<Datum>, cacheable: bool) -> Result<Datum> {
    if cacheable {
        if let Some(SubPlanCache::Value(v)) = get_cache(ex, idx) {
            return Ok(v.clone());
        }
    }
    let mut value: Option<Datum> = None;
    drive_subplan(ex, idx, args, |_ex, r| {
        if value.is_some() {
            return Err(error::scalar_subquery_multiple_rows());
        }
        value = Some(first_column(&r)?);
        Ok(true)
    })?;
    let v = value.unwrap_or(Datum::Null);
    if cacheable {
        set_cache(ex, idx, SubPlanCache::Value(v.clone()));
    }
    Ok(v)
}

/// `ROW(subquery)`: the single row as a record; no rows -> NULL; a second row -> 21000.
fn eval_row(ex: &mut Executor, idx: usize, args: Vec<Datum>, cacheable: bool) -> Result<Datum> {
    if cacheable {
        if let Some(SubPlanCache::Value(v)) = get_cache(ex, idx) {
            return Ok(v.clone());
        }
    }
    let mut value: Option<Datum> = None;
    drive_subplan(ex, idx, args, |_ex, r| {
        if value.is_some() {
            return Err(error::scalar_subquery_multiple_rows());
        }
        value = Some(Datum::record(r));
        Ok(true)
    })?;
    let v = value.unwrap_or(Datum::Null);
    if cacheable {
        set_cache(ex, idx, SubPlanCache::Value(v.clone()));
    }
    Ok(v)
}

/// `ARRAY(subquery)`: 1-D array of the first column of all rows (empty -> `{}`), NULLs kept.
fn eval_array(ex: &mut Executor, idx: usize, args: Vec<Datum>, cacheable: bool) -> Result<Datum> {
    if cacheable {
        if let Some(SubPlanCache::Value(v)) = get_cache(ex, idx) {
            return Ok(v.clone());
        }
    }
    let elem = out_types(ex, idx)
        .first()
        .map(|t| t.oid)
        .ok_or_else(|| PgError::internal("ARRAY sub-plan has no output column"))?;
    let mut items: Vec<Datum> = Vec::new();
    drive_subplan(ex, idx, args, |_ex, r| {
        items.push(first_column(&r)?);
        Ok(true)
    })?;
    // PG get_promoted_array_type: when the subquery column is itself an array, the rows are sub-arrays and
    // the result is one multidimensional array of their element type (`ARRAY(SELECT ARRAY[i, i*2] ..)`).
    let stacks = pgarbor_types::registry::stacks_in_array_constructor(&ex.se().env, elem);
    let v = match pgarbor_types::registry::element_type_of(&ex.se().env, elem).filter(|_| stacks) {
        Some(inner) => {
            check_accumulated_arrays(&items)?;
            Datum::array(pgarbor_types::array::subscript::construct(inner, items, true)?)
        }
        None => Datum::array(Array::from_vec(elem, items)),
    };
    if cacheable {
        set_cache(ex, idx, SubPlanCache::Value(v.clone()));
    }
    Ok(v)
}

/// The sub-arrays of `ARRAY(SELECT ..)` are accumulated like `array_agg`'s inputs, with its errors.
fn check_accumulated_arrays(items: &[Datum]) -> Result<()> {
    let subscript = |text: &str| PgError::new(pgarbor_common::SqlState::ARRAY_SUBSCRIPT_ERROR, text);
    let mut first: Option<&Array> = None;
    for item in items {
        let array = match item {
            Datum::Null => {
                let state = pgarbor_common::SqlState::NULL_VALUE_NOT_ALLOWED;
                return Err(PgError::new(state, "cannot accumulate null arrays"));
            }
            Datum::Array(a) => a,
            _ => return Ok(()),
        };
        match first {
            None if array.dims.is_empty() => return Err(subscript("cannot accumulate empty arrays")),
            None => first = Some(array),
            Some(first) if first.dims != array.dims => {
                return Err(subscript("cannot accumulate arrays of different dimensionality"));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Split the evaluated ANY/ALL test into one value per compared column.
fn split_test(v: Datum, n: usize) -> Result<Vec<Datum>> {
    if n == 1 {
        return Ok(vec![v]);
    }
    match v {
        Datum::Record(vs) if vs.len() == n => Ok(vs.into_fields()),
        Datum::Null => Ok(vec![Datum::Null; n]),
        other => Err(PgError::internal(format!(
            "ANY/ALL test of {n} columns evaluated to {}",
            other.variant_name()
        ))),
    }
}

/// Three-valued truth of an operator result.
fn to_tv(d: &Datum) -> Result<Option<bool>> {
    match d {
        Datum::Null => Ok(None),
        Datum::Bool(b) => Ok(Some(*b)),
        other => Err(PgError::internal(format!("comparison in sub-plan returned {}", other.variant_name()))),
    }
}

/// Compare the test values with one sub-plan row (three-valued), as PG `make_row_comparison_op` builds
/// the test: `=` holds when every column does (AND), `<>` when any column does (OR), and an ordering
/// operator (`sp.eq_ops` given) is decided by the first unequal column.
fn row_matches(ex: &mut Executor, sp: &SubPlanRef, tys: &[(TypeId, TypeId)], test: &[Datum], r: &[Datum]) -> Result<Option<bool>> {
    let ops: &[OpRef] = &sp.ops;
    let n = ops.len();
    if tys.len() < n || test.len() < n || r.len() < n {
        return Err(PgError::internal("ANY/ALL sub-plan row width does not match its comparison operators"));
    }
    if !sp.eq_ops.is_empty() {
        if sp.eq_ops.len() != n {
            return Err(PgError::internal("ANY/ALL row comparison without one equality operator per column"));
        }
        for i in 0..n {
            if i + 1 < n {
                match column_matches(ex, &sp.eq_ops[i], tys[i], &test[i], &r[i])? {
                    Some(true) => continue,
                    Some(false) => {}
                    None => return Ok(None),
                }
            }
            return column_matches(ex, &ops[i], tys[i], &test[i], &r[i]);
        }
    }
    let any_column = n > 1 && ops.iter().all(|o| o.name == "<>");
    let mut acc = Some(!any_column);
    for i in 0..n {
        let tv = column_matches(ex, &ops[i], tys[i], &test[i], &r[i])?;
        acc = if any_column { or3(acc, tv) } else { and3(acc, tv) };
        if acc == Some(any_column) {
            break;
        }
    }
    Ok(acc)
}

/// `l op r` for one column. A NULL on either side gives NULL (the comparison operators are strict) and
/// the operator is not called for it.
fn column_matches(ex: &mut Executor, op: &OpRef, (lty, rty): (TypeId, TypeId), l: &Datum, r: &Datum) -> Result<Option<bool>> {
    if l.is_null() || r.is_null() {
        return Ok(None);
    }
    let d = eval_call::call_operator(ex, op, &[l.clone(), r.clone()], &[lty, rty], TypeId::BOOL)?;
    to_tv(&d)
}

/// Running state of an ANY/ALL probe.
#[derive(Default)]
struct QState {
    any_row: bool,
    saw_null: bool,
    /// Decisive result: TRUE for ANY (first TRUE row), FALSE for ALL (first FALSE row).
    decided: Option<bool>,
}

/// Process one sub-plan row; `Ok(false)` stops the probe.
fn quant_step(
    ex: &mut Executor,
    sp: &SubPlanRef,
    tys: &[(TypeId, TypeId)],
    test: &[Datum],
    r: &[Datum],
    is_all: bool,
    st: &mut QState,
) -> Result<bool> {
    st.any_row = true;
    match row_matches(ex, sp, tys, test, r)? {
        Some(b) if b != is_all => {
            st.decided = Some(b);
            Ok(false)
        }
        Some(_) => Ok(true),
        None => {
            st.saw_null = true;
            Ok(true)
        }
    }
}

/// Final ANY/ALL result from the probe state (module docs).
fn quant_result(st: &QState, is_all: bool) -> Datum {
    if let Some(b) = st.decided {
        return Datum::Bool(b);
    }
    if !st.any_row {
        return Datum::Bool(is_all);
    }
    if st.saw_null {
        Datum::Null
    } else {
        Datum::Bool(is_all)
    }
}

/// Rows of an uncorrelated ANY/ALL sub-plan, executed once and cached.
fn cached_rows(ex: &mut Executor, idx: usize, args: Vec<Datum>) -> Result<Rc<Vec<Row>>> {
    if let Some(SubPlanCache::Rows(rows)) = get_cache(ex, idx) {
        return Ok(Rc::clone(rows));
    }
    let mut rows: Vec<Row> = Vec::new();
    drive_subplan(ex, idx, args, |_ex, r| {
        rows.push(r);
        Ok(true)
    })?;
    let rc = Rc::new(rows);
    set_cache(ex, idx, SubPlanCache::Rows(Rc::clone(&rc)));
    Ok(rc)
}

/// The epochs of the parameter frames that `args` are read from.
fn frames_read(ex: &Executor, args: &[BoundExpr]) -> Vec<u64> {
    let mut frames = Vec::new();
    for arg in args {
        arg.any(&mut |e| {
            if let ExprKind::OuterRef(o) = &e.kind {
                let epochs = &ex.rt.outer_epochs;
                frames.extend(epochs.len().checked_sub(o.levels_up as usize + 1).and_then(|i| epochs.get(i)));
            }
            false
        });
    }
    frames
}

/// Hashed `x IN (subquery)` (module docs): the distinct encoded rows of the sub-plan, built once per
/// execution, and again whenever the query that owns it is rescanned with its parameters (PG `chgParam`), whether or
/// not their values are others: -0 is equal to 0, and a volatile sub-select gives other rows anyway.
fn eval_hashed_any(ex: &mut Executor, sp: &SubPlanRef, args: Vec<Datum>, test: &[Datum], cols: &[KeyColumn]) -> Result<Datum> {
    let idx = sp.plan_id as usize;
    let n = test.len();
    let frames = frames_read(ex, &sp.args);
    if !matches!(get_cache(ex, idx), Some(SubPlanCache::Hashed(rows)) if rows.frames == frames) {
        let mut rows = HashedRows { frames, ..HashedRows::default() };
        drive_subplan(ex, idx, args, |ex, r| {
            let key = encode_row(ex, cols, &widened(cols, r.get(..n).unwrap_or_default()))?;
            if key.iter().any(Option::is_none) {
                rows.partial.insert(key);
            } else {
                rows.full.insert(key);
            }
            Ok(true)
        })?;
        set_cache(ex, idx, SubPlanCache::Hashed(Rc::new(rows)));
    }
    let rows = match get_cache(ex, idx) {
        Some(SubPlanCache::Hashed(rows)) => Rc::clone(rows),
        _ => return Err(PgError::internal("hashed ANY sub-plan cache missing")),
    };

    let key = encode_row(ex, cols, &widened(cols, test))?;
    let complete = key.iter().all(Option::is_some);
    if complete && rows.full.contains(&key) {
        return Ok(Datum::Bool(true));
    }
    if sp.unknown_eq_false {
        return Ok(Datum::Bool(false));
    }
    // No row is equal; the result is NULL when a NULL is all that keeps some row from being equal. A
    // complete row can only be such a row when the test value itself has a NULL (PG `findPartialMatch`).
    let unknown = rows.partial.iter().any(|r| may_equal(&key, r))
        || (!complete && rows.full.iter().any(|r| may_equal(&key, r)));
    Ok(if unknown { Datum::Null } else { Datum::Bool(false) })
}

/// `vals` as the key columns take them, when the two sides of `=` have different types of one family.
fn widened(cols: &[KeyColumn], vals: &[Datum]) -> Vec<Datum> {
    let widen = |(col, v): (&KeyColumn, &Datum)| match v {
        Datum::Int2(x) if col.ty == TypeId::INT8 => Datum::Int8(i64::from(*x)),
        Datum::Int4(x) if col.ty == TypeId::INT8 => Datum::Int8(i64::from(*x)),
        Datum::Float4(x) if col.ty.oid == oids::FLOAT8 => Datum::Float8(f64::from(*x)),
        other => other.clone(),
    };
    cols.iter().zip(vals).map(widen).collect()
}

/// Encoded form of one row of a hashed ANY sub-plan (or of its test values).
fn encode_row(ex: &Executor, cols: &[KeyColumn], vals: &[Datum]) -> Result<EncodedRow> {
    if cols.len() < vals.len() || vals.is_empty() {
        return Err(PgError::internal("hashed ANY sub-plan row width does not match its test"));
    }
    pgarbor_types::keycodec::refuse_indeterminate_hash(cols, vals)?;
    let encode = |(col, v): (&KeyColumn, &Datum)| if v.is_null() { Ok(None) } else { encode_one(ex, col, v).map(Some) };
    cols.iter().zip(vals).map(encode).collect()
}

/// Whether no column pair of the two rows is known to differ (a NULL never is).
fn may_equal(a: &EncodedRow, b: &EncodedRow) -> bool {
    a.iter().zip(b).all(|(x, y)| x.is_none() || y.is_none() || x == y)
}

/// `test op ANY (subquery)` and `test op ALL (subquery)` (`is_all`).
fn eval_quantified(
    ex: &mut Executor,
    sp: &SubPlanRef,
    idx: usize,
    row: &[Datum],
    args: Vec<Datum>,
    cacheable: bool,
    once: bool,
    is_all: bool,
) -> Result<Datum> {
    let test_expr = sp
        .test
        .as_deref()
        .ok_or_else(|| PgError::internal("ANY/ALL sub-plan without a test expression"))?;
    let test_val = eval::eval(ex, test_expr, row)?;
    let n = sp.ops.len();
    let test = split_test(test_val, n)?;
    let tys = out_types(ex, idx);
    if tys.len() < n {
        return Err(PgError::internal("ANY/ALL sub-plan has fewer output columns than comparison operators"));
    }

    // The hash table of an uncorrelated sub-plan is built once, volatile or not (`ExecHashSubPlan`).
    if sp.use_hash && !is_all && (once || !args.is_empty()) {
        let tested: Vec<TypeId> = match &test_expr.kind {
            ExprKind::Row(row) if n > 1 => row.args.iter().map(|a| a.ty).collect(),
            _ if n > 1 => tys.clone(),
            _ => vec![test_expr.ty],
        };
        let key_type = |(left, column): (&TypeId, &TypeId)| common_hash_type(*left, *column).filter(|_| left != column).unwrap_or(*column);
        let cols: Vec<KeyColumn> = tested
            .iter()
            .zip(&tys)
            .map(key_type)
            .zip(&sp.ops)
            .map(|(ty, op)| KeyColumn::asc(ty).collated(op.collation))
            .collect();
        return eval_hashed_any(ex, sp, args, &test, &cols);
    }

    // The operators of a comparison across types take the tested value's type on the left.
    let lefts: Vec<TypeId> = match &test_expr.kind {
        ExprKind::Row(row) if n > 1 => row.args.iter().map(|a| a.ty).collect(),
        // A row folded to one value: each column is compared as the type it is compared with.
        _ if n > 1 => tys.clone(),
        _ => vec![test_expr.ty],
    };
    let tys: Vec<(TypeId, TypeId)> = lefts.into_iter().zip(tys).collect();
    let mut st = QState::default();
    // PostgreSQL hashes a multi-column `IN` too, so the hashing is what misses a collation. Here the rows
    // are compared one by one (their NULLs need three-valued logic), after the same refusal.
    if n > 1 && cacheable && !is_all && sp.ops.iter().all(|op| op.name == "=") {
        let cols: Vec<KeyColumn> =
            out_types(ex, idx).iter().zip(&sp.ops).map(|(ty, op)| KeyColumn::asc(*ty).collated(op.collation)).collect();
        drive_subplan(ex, idx, args.clone(), |_, r| {
            pgarbor_types::keycodec::refuse_indeterminate_hash(&cols, r.get(..n).unwrap_or_default())?;
            Ok(false)
        })?;
    }

    // PG hashes an uncorrelated `IN` across types and over several columns too: such a sub-plan runs once.
    let hashed_by_pg = once && !is_all && sp.ops.iter().all(|op| op.name == "=");
    if cacheable || hashed_by_pg {
        let rows = cached_rows(ex, idx, args)?;
        for r in rows.iter() {
            if !quant_step(ex, sp, &tys, &test, r, is_all, &mut st)? {
                break;
            }
        }
    } else {
        drive_subplan(ex, idx, args, |ex, r| quant_step(ex, sp, &tys, &test, &r, is_all, &mut st))?;
    }
    let result = quant_result(&st, is_all);
    Ok(if sp.unknown_eq_false && result.is_null() { Datum::Bool(false) } else { result })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use pgarbor_common::SqlState;
    use pgarbor_plan::plan::OutCol;

    use pgarbor_types::context::IoConfig;

    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::{Runtime, RowSource, SubPlanRt};

    /// Test operator: yields `rows`, counts pulled rows and rescans.
    struct RowsOp {
        rows: Vec<Row>,
        pos: usize,
        pulled: Rc<Cell<u32>>,
        rescans: Rc<Cell<u32>>,
        fail: bool,
    }

    impl RowsOp {
        fn boxed(rows: Vec<Row>, pulled: &Rc<Cell<u32>>, rescans: &Rc<Cell<u32>>) -> Box<dyn RowSource> {
            Box::new(RowsOp { rows, pos: 0, pulled: Rc::clone(pulled), rescans: Rc::clone(rescans), fail: false })
        }
    }

    impl RowSource for RowsOp {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            if self.fail {
                return Err(PgError::internal("boom"));
            }
            match self.rows.get(self.pos) {
                Some(r) => {
                    self.pos += 1;
                    self.pulled.set(self.pulled.get() + 1);
                    Ok(Some(r.clone()))
                }
                None => Ok(None),
            }
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.pos = 0;
            self.rescans.set(self.rescans.get() + 1);
            Ok(())
        }
    }

    fn sub_rt(op: Box<dyn RowSource>, kind: SubLinkKind, initplan: bool, volatility: Volatility) -> SubPlanRt {
        SubPlanRt {
            id: 0,
            kind,
            n_params: 0,
            is_initplan: initplan,
            volatility,
            out: vec![OutCol { name: "c".to_string(), ty: TypeId::INT4 }],
            op: Some(op),
            cache: None,
        }
    }

    fn sub_ref(kind: SubLinkKind) -> SubPlanRef {
        SubPlanRef { plan_id: 0, kind, test: None, ops: Vec::new(), eq_ops: Vec::new(), args: Vec::new(), use_hash: false, unknown_eq_false: false }
    }

    /// Run `f` with a fresh executor over an in-memory transaction and the bootstrapped catalog.
    fn with_exec<T>(f: impl FnOnce(&mut Executor) -> T) -> T {
        let mut txn = MemTxn::new();
        let cell = Cell::new(1u128);
        let guc = NoGuc;
        let services = NoServices;
        let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &cell, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn int(v: i32) -> Datum {
        Datum::Int4(v)
    }

    #[test]
    fn exists_stops_after_first_row() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let rows = vec![vec![int(1)], vec![int(2)], vec![int(3)]];
        let op = RowsOp::boxed(rows, &pulled, &rescans);
        let r = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Exists, false, Volatility::Volatile));
            eval_subplan(ex, &sub_ref(SubLinkKind::Exists), &[])
        });
        assert_eq!(r.ok(), Some(Datum::Bool(true)));
        assert_eq!(pulled.get(), 1);
        assert_eq!(rescans.get(), 1);
    }

    #[test]
    fn exists_no_rows_is_false() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let op = RowsOp::boxed(Vec::new(), &pulled, &rescans);
        let r = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Exists, false, Volatility::Volatile));
            eval_subplan(ex, &sub_ref(SubLinkKind::Exists), &[])
        });
        assert_eq!(r.ok(), Some(Datum::Bool(false)));
    }

    #[test]
    fn scalar_two_rows_is_cardinality_error() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let op = RowsOp::boxed(vec![vec![int(1)], vec![int(2)]], &pulled, &rescans);
        let r = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Scalar, false, Volatility::Volatile));
            eval_subplan(ex, &sub_ref(SubLinkKind::Scalar), &[])
        });
        assert!(matches!(&r, Err(e) if e.sqlstate == SqlState::CARDINALITY_VIOLATION));
    }

    #[test]
    fn scalar_no_rows_is_null_and_one_row_is_value() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let empty = RowsOp::boxed(Vec::new(), &pulled, &rescans);
        let one = RowsOp::boxed(vec![vec![int(7)]], &pulled, &rescans);
        let (a, b) = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(empty, SubLinkKind::Scalar, false, Volatility::Volatile));
            ex.rt.subplans.push(sub_rt(one, SubLinkKind::Scalar, false, Volatility::Volatile));
            let mut s1 = sub_ref(SubLinkKind::Scalar);
            let a = eval_subplan(ex, &s1, &[]);
            s1.plan_id = 1;
            let b = eval_subplan(ex, &s1, &[]);
            (a, b)
        });
        assert_eq!(a.ok(), Some(Datum::Null));
        assert_eq!(b.ok(), Some(int(7)));
    }

    #[test]
    fn initplan_runs_once_for_many_probes() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let op = RowsOp::boxed(vec![vec![int(5)]], &pulled, &rescans);
        let results = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Scalar, true, Volatility::Stable));
            let sp = sub_ref(SubLinkKind::Scalar);
            let mut out = Vec::new();
            for _ in 0..3 {
                out.push(eval_subplan(ex, &sp, &[]));
            }
            out
        });
        assert_eq!(rescans.get(), 1);
        for r in results {
            assert_eq!(r.ok(), Some(int(5)));
        }
    }

    #[test]
    fn volatile_uncorrelated_initplan_runs_once() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let op = RowsOp::boxed(vec![vec![int(5)]], &pulled, &rescans);
        with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Scalar, true, Volatility::Volatile));
            let sp = sub_ref(SubLinkKind::Scalar);
            for _ in 0..3 {
                let _ = eval_subplan(ex, &sp, &[]);
            }
        });
        assert_eq!(rescans.get(), 1);
    }

    #[test]
    fn error_pops_frame_and_restores_operator() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let op = Box::new(RowsOp { rows: Vec::new(), pos: 0, pulled, rescans, fail: true });
        let (r, frames, restored) = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Exists, false, Volatility::Volatile));
            let r = eval_subplan(ex, &sub_ref(SubLinkKind::Exists), &[]);
            (r.is_err(), ex.rt.outer.len(), ex.rt.subplans[0].op.is_some())
        });
        assert!(r);
        assert_eq!(frames, 0);
        assert!(restored);
    }

    #[test]
    fn array_keeps_nulls_and_empty_is_empty_array() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let op = RowsOp::boxed(vec![vec![int(1)], vec![Datum::Null]], &pulled, &rescans);
        let op2 = RowsOp::boxed(Vec::new(), &pulled, &rescans);
        let (a, b) = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(op, SubLinkKind::Array, false, Volatility::Volatile));
            ex.rt.subplans.push(sub_rt(op2, SubLinkKind::Array, false, Volatility::Volatile));
            let a = eval_subplan(ex, &sub_ref(SubLinkKind::Array), &[]);
            let mut s2 = sub_ref(SubLinkKind::Array);
            s2.plan_id = 1;
            let b = eval_subplan(ex, &s2, &[]);
            (a, b)
        });
        assert_eq!(a.ok(), Some(Datum::array(Array::from_vec(TypeId::INT4.oid, vec![int(1), Datum::Null]))));
        assert_eq!(b.ok(), Some(Datum::array(Array::empty(TypeId::INT4.oid))));
    }

    #[test]
    fn row_subplan_returns_record_and_rejects_two_rows() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let mut rt_one = sub_rt(RowsOp::boxed(vec![vec![int(1), int(2)]], &pulled, &rescans), SubLinkKind::Row, false, Volatility::Volatile);
        rt_one.out = vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }];
        let op_two = RowsOp::boxed(vec![vec![int(1)], vec![int(2)]], &pulled, &rescans);
        let (a, b) = with_exec(|ex| {
            ex.rt.subplans.push(rt_one);
            ex.rt.subplans.push(sub_rt(op_two, SubLinkKind::Row, false, Volatility::Volatile));
            let a = eval_subplan(ex, &sub_ref(SubLinkKind::Row), &[]);
            let mut s2 = sub_ref(SubLinkKind::Row);
            s2.plan_id = 1;
            let b = eval_subplan(ex, &s2, &[]);
            (a, b)
        });
        assert_eq!(a.ok(), Some(Datum::record(vec![int(1), int(2)])));
        assert!(b.is_err());
    }

    #[test]
    fn quantified_test_value_split_rules() {
        assert_eq!(split_test(int(3), 1).ok(), Some(vec![int(3)]));
        assert_eq!(split_test(Datum::Null, 2).ok(), Some(vec![Datum::Null, Datum::Null]));
        assert!(split_test(int(3), 2).is_err());
    }

    #[test]
    fn quant_result_rules() {
        let none = QState::default();
        assert_eq!(quant_result(&none, false), Datum::Bool(false));
        assert_eq!(quant_result(&none, true), Datum::Bool(true));
        let nul = QState { any_row: true, saw_null: true, decided: None };
        assert_eq!(quant_result(&nul, false), Datum::Null);
        assert_eq!(quant_result(&nul, true), Datum::Null);
        let t = QState { any_row: true, saw_null: true, decided: Some(true) };
        assert_eq!(quant_result(&t, false), Datum::Bool(true));
    }

    /// `1 IN (select ...)` with rows {2, NULL} is NULL, {1, NULL} TRUE, no rows FALSE.
    #[test]
    fn in_subquery_three_valued() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let mk_sp = |plan_id: u32| SubPlanRef {
            plan_id,
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr { kind: ExprKind::Const(int(1)), ty: TypeId::INT4, collation: 0 })),
            ops: vec![OpRef {
                op: 96,
                proc: 65,
                name: "=".to_string(),
                volatility: Volatility::Immutable,
                strict: true,
                collation: 0,
            }],
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
        };
        let (a, b, c) = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(
                RowsOp::boxed(vec![vec![int(2)], vec![Datum::Null]], &pulled, &rescans),
                SubLinkKind::Any,
                false,
                Volatility::Volatile,
            ));
            ex.rt.subplans.push(sub_rt(
                RowsOp::boxed(vec![vec![int(1)], vec![Datum::Null]], &pulled, &rescans),
                SubLinkKind::Any,
                false,
                Volatility::Volatile,
            ));
            ex.rt.subplans.push(sub_rt(RowsOp::boxed(Vec::new(), &pulled, &rescans), SubLinkKind::Any, false, Volatility::Volatile));
            (eval_subplan(ex, &mk_sp(0), &[]), eval_subplan(ex, &mk_sp(1), &[]), eval_subplan(ex, &mk_sp(2), &[]))
        });
        assert_eq!(a.ok(), Some(Datum::Null));
        assert_eq!(b.ok(), Some(Datum::Bool(true)));
        assert_eq!(c.ok(), Some(Datum::Bool(false)));
    }

    /// `x > ALL (select ...)` over an empty sub-plan is TRUE.
    #[test]
    fn all_over_empty_is_true() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let sp = SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::All,
            test: Some(Box::new(BoundExpr { kind: ExprKind::Const(int(1)), ty: TypeId::INT4, collation: 0 })),
            ops: vec![OpRef {
                op: 521,
                proc: 147,
                name: ">".to_string(),
                volatility: Volatility::Immutable,
                strict: true,
                collation: 0,
            }],
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
        };
        let r = with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(RowsOp::boxed(Vec::new(), &pulled, &rescans), SubLinkKind::All, false, Volatility::Volatile));
            eval_subplan(ex, &sp, &[])
        });
        assert_eq!(r.ok(), Some(Datum::Bool(true)));
    }

    /// An uncorrelated init-plan used by an ANY probe runs once for many probes.
    #[test]
    fn initplan_any_runs_once() {
        let pulled = Rc::new(Cell::new(0));
        let rescans = Rc::new(Cell::new(0));
        let sp = SubPlanRef {
            plan_id: 0,
            kind: SubLinkKind::Any,
            test: Some(Box::new(BoundExpr { kind: ExprKind::Const(int(2)), ty: TypeId::INT4, collation: 0 })),
            ops: vec![OpRef {
                op: 96,
                proc: 65,
                name: "=".to_string(),
                volatility: Volatility::Immutable,
                strict: true,
                collation: 0,
            }],
            eq_ops: Vec::new(),
            args: Vec::new(),
            use_hash: false,
            unknown_eq_false: false,
        };
        with_exec(|ex| {
            ex.rt.subplans.push(sub_rt(
                RowsOp::boxed(vec![vec![int(1)], vec![int(2)]], &pulled, &rescans),
                SubLinkKind::Any,
                true,
                Volatility::Stable,
            ));
            for _ in 0..4 {
                let _ = eval_subplan(ex, &sp, &[]);
            }
        });
        assert_eq!(rescans.get(), 1);
    }
}
