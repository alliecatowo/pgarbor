//! Catalog-defined aggregate support routines and moving-window execution for [`super`].

use super::*;

/// Support routines are resolved by OID in the same statement snapshot as the aggregate.
pub(crate) struct CatalogCall {
    /// Inverse transition function, set only for the moving-aggregate implementation.
    pub(super) inverse: Option<SupportFunction>,
    result_type: TypeId,
    /// `aggkind` is ordered-set or hypothetical-set.
    pub(super) ordered_set: bool,
    pub(super) initial: Datum,
    pub(super) transition: SupportFunction,
    pub(super) combine_fn: Option<SupportFunction>,
    final_fn: Option<SupportFunction>,
    pub(super) state_type: TypeId,
    transition_types: Vec<TypeId>,
    pub(super) combine_types: Vec<TypeId>,
    final_types: Vec<TypeId>,
    /// Input collation, which every support function is called with.
    pub(super) collation: Oid,
}

pub(super) struct SupportFunction {
    pub(super) oid: Oid,
    pub(super) strict: bool,
    user_function: Option<Box<Function>>,
}

impl SupportFunction {
    fn resolve(cx: &ExecContext, oid: Oid, owner: Oid) -> Result<Self> {
        if let Some(p) = builtin_proc(oid) {
            if p.kind != ProcKind::Function || p.retset {
                return Err(PgError::internal("aggregate support function must be a non-SRF scalar function"));
            }
            crate::perm::require_builtin_privilege_as(&cx.se, oid, owner)?;
            return Ok(Self { oid, strict: p.strict, user_function: None });
        }
        let f = crate::plfunc::lookup(cx, oid)?;
        if f.kind != FuncKind::Function || f.retset {
            return Err(PgError::internal("aggregate support function must be a non-SRF scalar function"));
        }
        // nodeAgg.c checks support-function EXECUTE as the aggregate owner. When the support
        // function is SECURITY DEFINER, `call_checked_function` -> `with_function_context`
        // switches to its owner for the body.
        crate::perm::require_function_privilege_as(&cx.se, &f, owner)?;
        Ok(Self { oid, strict: f.strict, user_function: Some(Box::new(f)) })
    }

    pub(super) fn call(&self, ex: &mut Executor, args: Vec<Datum>, types: &[TypeId], result: TypeId, collation: Oid) -> Result<Datum> {
        if let Some(function) = &self.user_function {
            let shape = crate::plfunc::CallShape { result_type: result, collation, want_set: false, const_args: false };
            return crate::plfunc::call_checked_function(&mut *ex.cx, function.as_ref().clone(), args, types.to_vec(), shape)
                .map(|output| output.into_scalar());
        }
        let handle = resolve_support_handle(ex, self.oid)?;
        call_collated(ex, &handle, &args, types, result, collation)
    }
}

impl CatalogCall {
    pub(super) fn resolve(cx: &ExecContext, call: &AggCall) -> Result<Self> {
        let direct: Vec<TypeId> = call.direct_args.iter().map(|a| a.ty).collect();
        let args = call.args.iter().chain(call.order_by.iter().map(|o| &o.expr));
        let collation = args.map(|e| e.collation).find(|c| *c != 0).unwrap_or(0);
        Self::lookup(cx, call.agg, &direct, &call.arg_types, call.result_type, false, collation)
    }

    /// `moving` picks the moving-aggregate implementation (MSFUNC, MSTYPE, MINITCOND, MFINALFUNC)
    /// when the aggregate has one.
    fn lookup(
        cx: &ExecContext,
        agg: Oid,
        direct_types: &[TypeId],
        arg_types: &[TypeId],
        result_type: TypeId,
        moving: bool,
        collation: Oid,
    ) -> Result<Self> {
        let env = &cx.se.env;
        let snap = env.snapshot();
        let def = snap.aggregate_def(agg).ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_FUNCTION, format!("aggregate with OID {agg} does not exist"))
        })?;
        let function = snap.function(agg)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for function {agg}")))?;
        crate::perm::require_function_privilege(&cx.se, function)?;

        // A polymorphic state type takes its concrete type from this call's inputs.
        let moving = moving && def.mtransfn != 0 && def.minvtransfn != 0;
        let (transfn, finalfn, mut state_oid, initval, finalextra) = if moving {
            (def.mtransfn, def.mfinalfn, def.mtranstype, &def.minitval, def.mfinalextra)
        } else {
            (def.transfn, def.finalfn, def.transtype, &def.initval, def.finalextra)
        };
        if registry::is_polymorphic(state_oid) {
            let actual: Vec<Oid> = direct_types.iter().chain(arg_types).map(|t| t.oid).collect();
            state_oid = pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(
                env, &actual, &function.in_arg_types(), state_oid,
            )?.1;
        }
        let state_type = TypeId::of(state_oid);
        for ty in std::iter::once(&state_type).chain(arg_types).chain(std::iter::once(&result_type)) {
            // `_record` is pseudo-typed in the catalog but is an ordinary array (it has an element type).
            let info = registry::type_info(env, ty.oid)?;
            if info.typtype == b'p' && info.elem == 0 {
                return Err(PgError::unimplemented("EXE-19", "pseudo-types in user-defined aggregates"));
            }
        }

        let initial = match initval {
            Some(text) => io::input(&IoCtx::new(env, &cx.se.io), state_type, text)?,
            None => Datum::Null,
        };
        let transition = SupportFunction::resolve(cx, transfn, function.owner)?;
        let combine_fn = if !moving && def.combinefn != 0 {
            Some(SupportFunction::resolve(cx, def.combinefn, function.owner)?)
        } else {
            None
        };
        let final_fn = if finalfn == 0 { None } else { Some(SupportFunction::resolve(cx, finalfn, function.owner)?) };
        let inverse = if moving { Some(SupportFunction::resolve(cx, def.minvtransfn, function.owner)?) } else { None };
        let mut transition_types = vec![state_type];
        transition_types.extend_from_slice(arg_types);
        let combine_types = vec![state_type, state_type];
        // The final function receives the state, the direct arguments of an ordered-set
        // aggregate and, with FINALFUNC_EXTRA, a NULL placeholder per aggregated argument.
        let mut final_types = vec![state_type];
        final_types.extend_from_slice(direct_types);
        if finalextra {
            final_types.extend_from_slice(arg_types);
        }
        Ok(Self { ordered_set: def.kind != b'n', inverse, result_type, initial, transition, combine_fn, final_fn, state_type, transition_types, combine_types, final_types, collation })
    }
}

impl AggInstance {
    pub(super) fn transition(&mut self, ex: &mut Executor, c: &AggCallRt, args: &[Datum]) -> Result<()> {
        match &mut self.state {
            GroupState::Builtin(state) => {
                let args = match crate::json_casts::builder(&c.call.name) {
                    Some(layout) => crate::json_casts::convert_args(ex.cx, layout, args, &c.call.arg_types)?,
                    None => std::borrow::Cow::Borrowed(args),
                };
                let args = &*args;
                with_collated_ctx(&*ex.cx, c.collation, &c.call.arg_types, c.call.result_type, |fc| state.transition(args, fc))
            }
            GroupState::Deferred => Err(PgError::internal("aggregate with direct arguments has no sort keys")),
            GroupState::Catalog { value, no_transition_value, .. } => {
                let catalog = c.catalog.as_ref().ok_or_else(|| PgError::internal("missing aggregate definition"))?;
                // nodeAgg.c: a strict transition can seed from its first input if INITCOND
                // was omitted. A NULL returned by the transition never re-enables seeding.
                if catalog.transition.strict {
                    if args.iter().any(Datum::is_null) {
                        return Ok(());
                    }
                    if *no_transition_value {
                        *value = args.first().cloned().ok_or_else(|| PgError::internal("missing aggregate seed argument"))?;
                        *no_transition_value = false;
                        return Ok(());
                    }
                    if value.is_null() {
                        return Ok(());
                    }
                }
                let mut values = Vec::with_capacity(args.len() + 1);
                values.push(value.clone());
                values.extend_from_slice(args);
                *value = catalog.transition.call(ex, values, &catalog.transition_types, catalog.state_type, catalog.collation)?;
                *no_transition_value = false;
                Ok(())
            }
        }
    }
}

/// Transition state of a user-defined aggregate over one window frame.
struct MovingState {
    value: Datum,
    no_transition_value: bool,
    /// Rows the state currently includes (rows skipped by a strict function do not count).
    count: usize,
}

impl CatalogCall {
    fn start(&self) -> MovingState {
        MovingState { value: self.initial.clone(), no_transition_value: self.initial.is_null(), count: 0 }
    }

    fn add(&self, ex: &mut Executor, state: &mut MovingState, args: &[Datum]) -> Result<()> {
        if self.transition.strict {
            if args.iter().any(Datum::is_null) {
                return Ok(());
            }
            if state.no_transition_value {
                state.value = args.first().cloned().ok_or_else(|| PgError::internal("missing aggregate seed argument"))?;
                state.no_transition_value = false;
                state.count = 1;
                return Ok(());
            }
            if state.value.is_null() {
                return Ok(());
            }
        }
        let mut values = vec![state.value.clone()];
        values.extend_from_slice(args);
        state.value = self.transition.call(ex, values, &self.transition_types, self.state_type, self.collation)?;
        state.no_transition_value = false;
        state.count += 1;
        if self.inverse.is_some() && state.value.is_null() {
            return Err(PgError::new(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "moving-aggregate transition function must not return null",
            ));
        }
        Ok(())
    }

    /// Remove the oldest row. `false` means the state has to be rebuilt from the frame.
    fn remove(&self, ex: &mut Executor, state: &mut MovingState, args: &[Datum]) -> Result<bool> {
        let Some(inverse) = &self.inverse else { return Ok(false) };
        if self.transition.strict && args.iter().any(Datum::is_null) {
            return Ok(true);
        }
        if state.count <= 1 {
            *state = self.start();
            return Ok(true);
        }
        let mut values = vec![state.value.clone()];
        values.extend_from_slice(args);
        state.value = inverse.call(ex, values, &self.transition_types, self.state_type, self.collation)?;
        state.count -= 1;
        Ok(!state.value.is_null())
    }

    pub(super) fn finish(&self, ex: &mut Executor, value: &Datum, direct: &[Datum]) -> Result<Datum> {
        let Some(final_fn) = &self.final_fn else { return Ok(value.clone()) };
        // FINALFUNC_EXTRA receives NULL placeholders, even for a nonempty group.
        let mut args = vec![value.clone()];
        args.extend_from_slice(direct);
        args.resize(self.final_types.len(), Datum::Null);
        final_fn.call(ex, args, &self.final_types, self.result_type, self.collation)
    }
}

/// Result of a user-defined aggregate window call for every row of a partition. A frame whose head
/// moves uses the moving-aggregate functions, as nodeWindowAgg.c does; `head_moves` is false when
/// the call may not use them. With `peers_share_result` (the frame ends at CURRENT ROW or UNBOUNDED
/// FOLLOWING and excludes nothing) a row whose frame has the same head as the previous one and
/// already covers it takes that result without another final-function call. `restarts` reads every
/// frame again from its rows.
pub(crate) fn user_window_aggregate(
    ex: &mut Executor,
    call: &WindowCall,
    head_moves: bool,
    peers_share_result: bool,
    restarts: bool,
    input: &WindowInput,
    frames: &[WinFrame],
) -> Result<Vec<Datum>> {
    let collation = call.args.first().map_or(0, |a| a.collation);
    let catalog = CatalogCall::lookup(ex.cx, call.func, &[], &call.arg_types, call.result_type, head_moves, collation)?;
    let mut out: Vec<Datum> = Vec::with_capacity(frames.len());
    let mut state = catalog.start();
    // The state covers `[lo, hi)`.
    let (mut lo, mut hi) = (0usize, 0usize);
    let mut counter = 0u32;
    for (current, f) in frames.iter().enumerate() {
        if peers_share_result && f.start == lo && current < hi
            && let Some(previous) = out.last().cloned() {
                out.push(previous);
                continue;
            }
        // A head that moved needs the inverse function, even when FILTER rejected every row that
        // left (nodeWindowAgg.c restarts such a frame).
        let head_kept = f.start == lo || (catalog.inverse.is_some() && f.start > lo && f.start < hi);
        let mut reuse = !restarts && f.excluded.is_empty() && head_kept && f.end >= hi;
        if reuse {
            for row in lo..f.start {
                let Some(args) = input.args(ex, row)? else { continue };
                if !catalog.remove(ex, &mut state, &args)? {
                    reuse = false;
                    break;
                }
            }
        }
        if !reuse {
            state = catalog.start();
            hi = f.start;
        }
        for row in hi..f.end {
            ex.tick(&mut counter)?;
            if f.excluded.binary_search(&row).is_err()
                && let Some(args) = input.args(ex, row)? {
                    catalog.add(ex, &mut state, &args)?;
                }
        }
        // A state built around excluded rows cannot be extended.
        (lo, hi) = if f.excluded.is_empty() { (f.start, f.end) } else { (usize::MAX, usize::MAX) };
        out.push(catalog.finish(ex, &state.value, &[])?);
    }
    Ok(out)
}
