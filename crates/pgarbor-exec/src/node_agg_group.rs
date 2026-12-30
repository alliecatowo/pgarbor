//! Aggregate call setup, group lookup, per-row feeding, and group emission helpers for [`super`].

use super::*;

/// The builtin aggregate that runs user aggregate `agg`, when the two share an `internal` state and
/// the same builtin support functions. Only the builtin's own state can hold an `internal` value.
pub(super) fn builtin_equivalent(cx: &ExecContext, agg: Oid) -> Result<Option<Oid>> {
    let snap = cx.se.env.snapshot();
    let (Some(def), Some(function)) = (snap.aggregate_def(agg), snap.function(agg)) else { return Ok(None) };
    if def.transtype != oids::INTERNAL {
        return Ok(None);
    }
    let (Some(transfn), Some(finalfn)) = (builtin_proc(def.transfn), builtin_proc(def.finalfn)) else {
        return Ok(None);
    };
    let found = AGGREGATES.iter().find(|a| {
        a.transtype == oids::INTERNAL
            && a.transfn == transfn.name
            && a.finalfn == finalfn.name
            && (a.kind == AggKind::Normal) == (def.kind == b'n')
    });
    let Some(found) = found else { return Ok(None) };
    crate::perm::require_function_privilege(&cx.se, function)?;
    Ok(Some(found.oid))
}

impl AggCallRt {
    /// Whether a sort key of this call has an operator of its own (`ORDER BY x USING <op>`).
    pub(super) fn sorts_by_operator(&self) -> bool {
        self.sort_keys.iter().any(|k| k.using_op.is_some())
    }
}

/// The rows of a sorted DISTINCT aggregate without the repeats: a row repeats the one before it when every
/// sort key compares equal and the arguments are equal under the DISTINCT columns (PG `process_ordered_aggregate_multi`
/// compares the sorted rows with the equality operator of each sort key).
fn drop_repeats(ex: &mut Executor, c: &AggCallRt, sorted: Vec<(Vec<Datum>, Vec<Datum>)>) -> Result<Vec<(Vec<Datum>, Vec<Datum>)>> {
    let mut kept: Vec<(Vec<Datum>, Vec<Datum>)> = Vec::with_capacity(sorted.len());
    for item in sorted {
        let repeat = match kept.last() {
            Some(prev) => {
                crate::sortutil::compare_keys(ex, &c.sort_keys, &prev.0, &item.0)? == std::cmp::Ordering::Equal
                    && match (
                        try_encode_hash_key_vec(&ex.se().env, &c.distinct_cols, &prev.1)?,
                        try_encode_hash_key_vec(&ex.se().env, &c.distinct_cols, &item.1)?,
                    ) {
                        (Some(a), Some(b)) => a == b,
                        _ => record_keys_match(&ex.se().env, &c.distinct_cols, &prev.1, &item.1)?,
                    }
            }
            None => false,
        };
        if !repeat {
            kept.push(item);
        }
    }
    Ok(kept)
}

/// Whether `n.input` already delivers rows ordered by `n.group_keys` (when `Sorted`) followed by
/// `sort_keys` as a prefix of an explicit `Sort` node's keys.
pub(super) fn input_presorted_by(n: &AggregateNode, sort_keys: &[SortKeyRt]) -> bool {
    if n.split != AggSplit::Simple || n.grouping_sets.is_some() || matches!(n.strategy, AggStrategy::Hashed) {
        return false;
    }
    let NodeKind::Sort(sort) = &n.input.kind else {
        return false;
    };
    let prefix = n.group_keys.len();
    if prefix > 0 {
        if !matches!(n.strategy, AggStrategy::Sorted) || sort.keys.len() < prefix {
            return false;
        }
        if !n.group_keys.iter().zip(&sort.keys[..prefix]).all(|(g, s)| {
            s.expr == *g && s.using_op.is_none() && s.expr.collation == g.collation
        }) {
            return false;
        }
    }
    let Some(rest) = sort.keys.get(prefix..) else {
        return false;
    };
    if rest.len() < sort_keys.len() {
        return false;
    }
    sort_keys.iter().zip(rest).all(|(want, have)| {
        want.using_op.is_none()
            && have.using_op.is_none()
            && want.expr == have.expr
            && want.descending == have.descending
            && want.nulls_first == have.nulls_first
            && want.collation == have.expr.collation
    })
}

/// Static information of one aggregate call.
pub(super) fn build_call(c: &AggCall) -> AggCallRt {
    let mut order_exprs: Vec<KeySource> = c
        .order_by
        .iter()
        .map(|k| match c.args.iter().position(|a| c.distinct && *a == k.expr) {
            Some(i) => KeySource::Arg(i),
            None => KeySource::Expr(k.expr.clone()),
        })
        .collect();
    let mut sort_keys: Vec<SortKeyRt> = c.order_by.iter().map(SortKeyRt::from_spec).collect();
    if c.distinct && order_sensitive(c.agg, &c.arg_types) {
        // Built exactly as `ORDER BY` keys are. Collation 0: v1 sorts by code point whatever the
        // collation (see `SortKeySpec::collation`), and `ORDER BY` keys carry none either.
        for (i, a) in c.args.iter().enumerate() {
            order_exprs.push(KeySource::Arg(i));
            sort_keys.push(SortKeyRt::from_spec(&SortKeySpec {
                expr: a.clone(),
                descending: false,
                nulls_first: false,
                collation: 0,
                using_op: None,
            }));
        }
    }
    AggCallRt {
        call: c.clone(),
        catalog: None,
        order_exprs,
        sort_keys,
        // An ordered-set aggregate takes its values from the sort. A hypothetical-set one compares each column
        // under its own collation (`SortOrder::collation`).
        collation: match builtin_aggregate(c.agg).map(|a| a.kind) {
            Some(AggKind::Hypothetical) => 0,
            _ => c.args.iter().chain(c.order_by.iter().map(|o| &o.expr)).map(|e| e.collation).find(|c| *c != 0).unwrap_or(0),
        },
        distinct_cols: c.args.iter().map(|a| KeyColumn::asc(a.ty).collated(a.collation)).collect(),
        has_record_distinct: false,
        share_from: None,
    }
}

/// PG `find_compatible_aggref`: two catalog aggregate calls over the same input, with the same filter,
/// DISTINCT and ORDER BY, and the same transition function, state type and initial value, keep one
/// transition state between them.
pub(super) fn shares_transition(cx: &ExecContext, a: &AggCallRt, b: &AggCallRt) -> bool {
    let (Some(ca), Some(cb)) = (&a.catalog, &b.catalog) else {
        return false;
    };
    if ca.ordered_set || cb.ordered_set || ca.inverse.is_some() || cb.inverse.is_some() {
        return false;
    }
    let (x, y) = (&a.call, &b.call);
    if !x.direct_args.is_empty() || !y.direct_args.is_empty() || a.collation != b.collation {
        return false;
    }
    if x.args != y.args
        || x.filter != y.filter
        || x.star != y.star
        || x.arg_types != y.arg_types
        || x.distinct != y.distinct
        || x.order_by != y.order_by
    {
        return false;
    }
    // A volatile input is evaluated for each aggregate that names it (PG `find_compatible_agg`).
    let inputs = x.args.iter().chain(&x.filter).chain(x.order_by.iter().map(|k| &k.expr));
    if inputs.into_iter().any(pgarbor_plan::pushdown::is_volatile) {
        return false;
    }
    if ca.transition.oid != cb.transition.oid || ca.state_type != cb.state_type {
        return false;
    }
    let snap = cx.se.env.snapshot();
    match (snap.aggregate_def(x.agg), snap.aggregate_def(y.agg)) {
        (Some(p), Some(q)) => p.initval == q.initval,
        _ => false,
    }
}

/// A grouping set over `members` (indexes into `keys`). Mask bit k is set when key k is NOT a member.
pub(super) fn make_set(members: &[usize], keys: &[BoundExpr]) -> Result<SetDef> {
    let mut key_cols = Vec::with_capacity(members.len());
    for &k in members {
        let key = keys.get(k).ok_or_else(|| {
            PgError::internal(format!("grouping set refers to group key {k} of {}", keys.len()))
        })?;
        key_cols.push(KeyColumn::asc(key.ty).collated(key.collation));
    }
    let mut mask: u64 = 0;
    for k in 0..keys.len().min(MAX_MASK_KEYS) {
        if !members.contains(&k) {
            mask |= 1u64 << k;
        }
    }
    let column = |k: &BoundExpr| match k.kind {
        pgarbor_sql::ir::ExprKind::InputRef(slot) => Some(slot as usize),
        _ => None,
    };
    let kept: Vec<usize> = members.iter().filter_map(|&k| keys.get(k).and_then(column)).collect();
    let nulled = keys.iter().filter_map(column).filter(|slot| !kept.contains(slot)).collect();
    Ok(SetDef { members: members.to_vec(), key_cols, hash_procs: None, mask: mask as i64, nulled })
}

/// Fresh states for every aggregate call of a new group. Direct arguments are evaluated only at
/// finalization, over `row`, the group's first input row (`&[]` for the empty set without input).
pub(super) fn new_instances(ex: &mut Executor, calls: &[AggCallRt], row: &[Datum]) -> Result<Vec<AggInstance>> {
    let mut out = Vec::with_capacity(calls.len());
    for c in calls {
        let state = if let Some(catalog) = &c.catalog {
            GroupState::Catalog { value: catalog.initial.clone(), no_transition_value: catalog.initial.is_null() }
        } else if c.call.direct_args.is_empty() {
            builtin_state(ex, c, Vec::new())?
        } else {
            GroupState::Deferred
        };
        let direct_row = if c.call.direct_args.is_empty() { Vec::new() } else { row.to_vec() };
        let seen_rows = c.has_record_distinct.then(Vec::new);
        out.push(AggInstance { state, seen: HashSet::new(), seen_rows, has_unkeyed_seen: false, buf: Vec::new(), direct_row });
    }
    Ok(out)
}

fn builtin_state(ex: &mut Executor, c: &AggCallRt, direct_args: Vec<Datum>) -> Result<GroupState> {
    let spec = AggSpec {
        agg_oid: c.call.agg,
        arg_types: c.call.arg_types.clone(),
        result_type: c.call.result_type,
        direct_args,
        sort_orders: c
            .call
            .order_by
            .iter()
            .map(|k| SortOrder { descending: k.descending, nulls_first: k.nulls_first, collation: k.expr.collation })
            .collect(),
    };
    Ok(GroupState::Builtin(with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| {
        make_aggregate(&spec, fc)
    })?))
}

/// The transition value of an aggregate call.
fn state_value(ex: &Executor, c: &AggCallRt, inst: &AggInstance) -> Result<Datum> {
    match &inst.state {
        GroupState::Builtin(state) => {
            with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| state.finalize(fc))
        }
        GroupState::Catalog { value, .. } => Ok(value.clone()),
        // Built at finalization: there is no state while rows are read.
        GroupState::Deferred => Ok(Datum::Null),
    }
}

/// Whether the value of `expr` comes as it is out of a row that is stored: in a table, in a sort or in a hash table.
pub(super) fn is_stored(input: &PlanNode, expr: &BoundExpr) -> bool {
    let pgarbor_sql::ir::ExprKind::InputRef(slot) = &expr.kind else { return false };
    match &input.kind {
        NodeKind::SeqScan(_)
        | NodeKind::IndexScan(_)
        | NodeKind::BitmapHeapScan(_)
        | NodeKind::Sort(_)
        | NodeKind::Materialize(_)
        | NodeKind::Memoize(_)
        | NodeKind::CteScan(_) => true,
        NodeKind::Project(n) => n.exprs.get(*slot as usize).is_some_and(|e| is_stored(&n.input, e)),
        NodeKind::Filter(n) => is_stored(&n.input, expr),
        NodeKind::BindCtes(n) => is_stored(&n.input, expr),
        NodeKind::Limit(n) => is_stored(&n.input, expr),
        // The inner rows are those of the hash table.
        NodeKind::HashJoin(n) => (*slot as usize) >= n.outer.out.len() || is_stored(&n.outer, expr),
        _ => false,
    }
}

/// Feed one input row to every aggregate call of a group (FILTER, DISTINCT and ORDER BY handling). `memory`: where its
/// memory is followed, with the table and group there.
pub(super) fn feed_row(
    ex: &mut Executor,
    calls: &[AggCallRt],
    insts: &mut [AggInstance],
    row: &[Datum],
    mut memory: Option<(&mut HashMemory, usize, usize)>,
) -> Result<()> {
    for (i, (c, inst)) in calls.iter().zip(insts.iter_mut()).enumerate() {
        if c.share_from.is_some() {
            continue;
        }
        if let Some(filter) = &c.call.filter
            && !eval_qual(ex, filter, row)? {
                continue;
            }
        let mut args: Vec<Datum> = if c.call.star { Vec::new() } else { eval_exprs(ex, &c.call.args, row)? };
        if c.call.result_type.oid == oids::RECORD {
            crate::record_check::name_record_inputs(ex.cx, &c.call.args, &mut args)?;
        }
        // A sort key with its own operator can tell apart values that `=` does not (`USING *<` against `<`), so
        // the repeats of such a call are found after the sort (`drop_repeats`), not as the rows come.
        if c.call.distinct && !c.sorts_by_operator()
            && !insert_distinct(&ex.se().env, c, inst, &args)? {
                continue;
            }
        if c.sort_keys.is_empty() {
            inst.transition(ex, c, &args)?;
            if let Some((memory, table, group)) = &mut memory {
                memory.transition(ex.cx, (*table, *group, i), &args, || state_value(ex, c, inst));
            }
        } else {
            let mut keyvals = Vec::with_capacity(c.order_exprs.len());
            for source in &c.order_exprs {
                keyvals.push(match source {
                    KeySource::Arg(i) => args[*i].clone(),
                    KeySource::Expr(e) => eval(ex, e, row)?,
                });
            }
            inst.buf.push((keyvals, args));
        }
    }
    Ok(())
}

/// Finalize one aggregate call of a group: sort and feed the buffered rows when it has sort keys,
/// then produce the result.
fn finish_instance(ex: &mut Executor, c: &AggCallRt, inst: &mut AggInstance) -> Result<Datum> {
    if matches!(inst.state, GroupState::Deferred) {
        let direct = eval_exprs(ex, &c.call.direct_args, &inst.direct_row)?;
        inst.state = builtin_state(ex, c, direct)?;
    }
    if !c.sort_keys.is_empty() {
        let items = std::mem::take(&mut inst.buf);
        let mut sorted = items;
        sort_pairs(ex, &c.sort_keys, &mut sorted)?;
        if c.call.distinct && c.sorts_by_operator() {
            sorted = drop_repeats(ex, c, sorted)?;
        }
        for (_, args) in sorted.iter() {
            inst.transition(ex, c, args)?;
        }
    }
    match &inst.state {
        GroupState::Builtin(state) => {
            with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| state.finalize(fc))
        }
        GroupState::Catalog { value, .. } => {
            let catalog = c.catalog.as_ref().ok_or_else(|| PgError::internal("missing aggregate definition"))?;
            let direct = eval_exprs(ex, &c.call.direct_args, &inst.direct_row)?;
            catalog.finish(ex, value, &direct)
        }
        GroupState::Deferred => Err(PgError::internal("aggregate state was not built"))
    }
}

/// Output row of a finished group (module docs) when it passes HAVING.
pub(super) fn emit_group(
    ex: &mut Executor,
    calls: &[AggCallRt],
    set: &SetDef,
    grouping: bool,
    group: &mut Group,
    having: &Option<BoundExpr>,
) -> Result<Option<Row>> {
    let mut out: Row = Vec::with_capacity(group.keys.len() + calls.len() + 1);
    out.extend(group.keys.iter().cloned());
    for (i, c) in calls.iter().enumerate() {
        if let Some(j) = c.share_from {
            // The source call precedes this one, so it is already finished: copy its transition value.
            let shared = match &group.insts[j].state {
                GroupState::Catalog { value, no_transition_value } => {
                    GroupState::Catalog { value: value.clone(), no_transition_value: *no_transition_value }
                }
                _ => return Err(PgError::internal("a shared aggregate transition state is not a catalog state")),
            };
            group.insts[i].state = shared;
        }
        for &slot in &set.nulled {
            if let Some(value) = group.insts[i].direct_row.get_mut(slot) {
                *value = Datum::Null;
            }
        }
        let value = finish_instance(ex, c, &mut group.insts[i])?;
        out.push(value);
    }
    if grouping {
        out.push(Datum::Int8(set.mask));
    }
    if eval_opt_qual(ex, having, &out)? {
        Ok(Some(out))
    } else {
        Ok(None)
    }
}

/// Record `args` in `inst`'s DISTINCT set. Returns `true` if `args` was not seen before.
/// When a `record` column carries differing anonymous shapes, compares pairwise via
/// `compare::not_distinct` so PG 18.7 `42804` fires iff shared columns agree (`rowtypes.c:1036`).
fn insert_distinct(
    env: &dyn pgarbor_types::TypeEnv,
    c: &AggCallRt,
    inst: &mut AggInstance,
    args: &[Datum],
) -> Result<bool> {
    let key = try_encode_hash_key_vec(env, &c.distinct_cols, args)?;
    match key {
        Some(bytes) => {
            if inst.has_unkeyed_seen
                && let Some(rows) = &inst.seen_rows {
                    for prev in rows {
                        if record_keys_match(env, &c.distinct_cols, prev, args)? {
                            return Ok(false);
                        }
                    }
                }
            if !inst.seen.insert(bytes) {
                return Ok(false);
            }
            if let Some(rows) = &mut inst.seen_rows {
                rows.push(args.to_vec());
            }
            Ok(true)
        }
        None => {
            let rows = inst.seen_rows.get_or_insert_with(Vec::new);
            for prev in rows.iter() {
                if record_keys_match(env, &c.distinct_cols, prev, args)? {
                    return Ok(false);
                }
            }
            inst.has_unkeyed_seen = true;
            rows.push(args.to_vec());
            Ok(true)
        }
    }
}

/// Look up `member_vals` in `table`, falling back to pairwise `compare::not_distinct` when
/// anonymous `record` shapes differ (`rowtypes.c:1036`).
pub(super) fn lookup_group(
    env: &dyn pgarbor_types::TypeEnv,
    set: &SetDef,
    table: &SetTable,
    member_vals: &[Datum],
) -> Result<(Option<usize>, Option<Vec<u8>>)> {
    let key = try_encode_hash_key_vec(env, &set.key_cols, member_vals)?;
    match key {
        Some(bytes) => {
            for &gi in &table.unkeyed {
                let existing: Vec<Datum> = set.members.iter().map(|&k| table.groups[gi].keys[k].clone()).collect();
                if record_keys_match(env, &set.key_cols, &existing, member_vals)? {
                    return Ok((Some(gi), Some(bytes)));
                }
            }
            Ok((table.index.get(&bytes).copied(), Some(bytes)))
        }
        None => {
            for (gi, group) in table.groups.iter().enumerate() {
                let existing: Vec<Datum> = set.members.iter().map(|&k| group.keys[k].clone()).collect();
                if record_keys_match(env, &set.key_cols, &existing, member_vals)? {
                    return Ok((Some(gi), None));
                }
            }
            Ok((None, None))
        }
    }
}

/// Find the group of `kv`'s member keys in `table`, creating it (from `row`) when absent.
pub(super) fn find_or_create(
    ex: &mut Executor,
    calls: &[AggCallRt],
    set: &SetDef,
    table: &mut SetTable,
    kv: &[Datum],
    row: &[Datum],
) -> Result<usize> {
    let member_vals: Vec<Datum> = set.members.iter().map(|&k| kv[k].clone()).collect();
    let (found, bytes) = lookup_group(&ex.se().env, set, table, &member_vals)?;
    if let Some(gi) = found {
        return Ok(gi);
    }
    let mut keys = vec![Datum::Null; kv.len()];
    for &k in &set.members {
        keys[k] = kv[k].clone();
    }
    let insts = new_instances(ex, calls, row)?;
    table.groups.push(Group { place: 0, keys, insts });
    let gi = table.groups.len() - 1;
    match bytes {
        Some(bytes) => {
            table.index.insert(bytes, gi);
        }
        None => table.unkeyed.push(gi),
    }
    Ok(gi)
}

/// `IS NOT DISTINCT FROM` over key columns when comparing anonymous records with differing shapes:
/// uses `TypeId::RECORD` for `record` columns so `compare::record_cmp` compares shared columns by
/// runtime type and raises PG 18.7 `42804` iff shared columns agree (`rowtypes.c:1036`).
fn record_keys_match(env: &dyn pgarbor_types::TypeEnv, cols: &[KeyColumn], a: &[Datum], b: &[Datum]) -> Result<bool> {
    for ((col, x), y) in cols.iter().zip(a.iter()).zip(b.iter()) {
        let base = pgarbor_types::registry::base_type(env, col.ty.oid);
        let ty = match base {
            oids::RECORD => TypeId::RECORD,
            oids::RECORD_ARRAY => TypeId::of(oids::RECORD_ARRAY),
            _ => col.ty,
        };
        if !with_collation(env, col.collation, |env| compare::not_distinct(env, ty, x, y))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `IS NOT DISTINCT FROM` over all group keys (streaming mode group boundaries).
pub(super) fn keys_match(ex: &Executor, types: &[(TypeId, Oid)], a: &[Datum], b: &[Datum]) -> Result<bool> {
    for (((ty, collation), x), y) in types.iter().zip(a.iter()).zip(b.iter()) {
        if !with_collation(&ex.se().env, *collation, |env| compare::not_distinct(env, *ty, x, y))? {
            return Ok(false);
        }
    }
    Ok(true)
}
