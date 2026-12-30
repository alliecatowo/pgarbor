//! CREATE [OR REPLACE] AGGREGATE and aggregate lookup (amendment pgarbor-catalog-09). PG sources:
//! `commands/aggregatecmds.c` (`DefineAggregate`), `catalog/pg_aggregate.c` (`AggregateCreate`,
//! `lookup_agg_function`), `catalog/pg_proc.c` (`ProcedureCreate` replace checks),
//! `parser/parse_func.c` (`LookupFuncWithArgs` for OBJECT_AGGREGATE).
//!
//! The aggregate's `pg_proc` row is a `Function` with `kind = Aggregate`, language `internal`,
//! `prosrc = aggregate_dummy`, immutable, not strict, cost 1; its `pg_aggregate` row is an
//! `ExtObject::Aggregate` keyed by the same OID.
use crate::ddl::ext_operator::{func_signature, resolve_tn};
use crate::ddl::ext_spec::*;
use crate::env::CatalogEnv;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::oids;
use pgarbor_types::resolve::func::{resolve_function, FuncCall, FuncCandidate};

#[path = "ext_aggregate_helpers.rs"]
mod helpers;
use helpers::ReplaceAggregateTarget;

const LANG_INTERNAL: Oid = 12;
const BYTEA: Oid = 17;

fn is_polymorphic(t: Oid) -> bool {
    matches!(t, 2283 | 2277 | 2776 | 3500 | 3831 | 4537 | 5077 | 5078 | 5079 | 5080 | 4538)
}

fn typtype(env: &CatalogEnv, t: Oid) -> u8 {
    use pgarbor_types::context::TypeEnv;
    env.type_info(t).map(|i| i.typtype).unwrap_or(0)
}

/// Input argument types of an `AggArgsSpec` (`extractAggrArgTypes`).
pub fn agg_arg_types(env: &CatalogEnv, a: &AggArgsSpec) -> Result<Vec<Oid>> {
    a.args.iter().map(|x| resolve_tn(env, &x.ty)).collect()
}

/// PG `LookupFuncWithArgs(OBJECT_AGGREGATE, ...)`.
pub fn lookup_aggregate(env: &CatalogEnv, agg: &AggRef, missing_ok: bool) -> Result<Option<Oid>> {
    let mut types = Vec::with_capacity(agg.args.args.len());
    for a in &agg.args.args {
        match resolve_tn(env, &a.ty) {
            Ok(t) => types.push(t),
            Err(e) if missing_ok && e.sqlstate == SqlState::UNDEFINED_OBJECT => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    let cands = match env.function_candidates(agg.name.schema.as_deref(), &agg.name.name) {
        Ok(c) => c,
        Err(e) if missing_ok && e.sqlstate == SqlState::INVALID_SCHEMA_NAME => return Ok(None),
        Err(e) => return Err(e),
    };
    let found = cands.iter().filter(|c| c.arg_types == types).min_by_key(|c| c.path_pos);
    match found {
        Some(c) => {
            if c.kind != pgarbor_types::catalog_data::ProcKind::Aggregate {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("function {} is not an aggregate", func_signature(env, &agg.name, &types)),
                ));
            }
            Ok(Some(c.oid))
        }
        None if missing_ok => Ok(None),
        None if types.is_empty() => Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("aggregate {}(*) does not exist", agg.name.display()),
        )),
        None => Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("aggregate {} does not exist", func_signature(env, &agg.name, &types)),
        )),
    }
}

/// PG `lookup_agg_function`: returns (function OID, refined return type).
fn lookup_agg_function(env: &CatalogEnv, name: &QName, input: &[Oid], variadic: Oid) -> Result<(Oid, Oid)> {
    let sig = || func_signature(env, name, input);
    let cands = env.function_candidates(name.schema.as_deref(), &name.name)?;
    // PG calls func_get_detail with expand_variadic = false here: a trailing variadic parameter is
    // matched as the array it is, so `f(anyelement, anyarray)` finds `f(anyelement, VARIADIC anyarray)`.
    let declared: Vec<_> = cands.iter().map(|c| FuncCandidate { variadic: 0, ..c.clone() }).collect();
    let call = FuncCall {
        name: name.name.clone(),
        arg_types: input.to_vec(),
        arg_names: vec![None; input.len()],
        // PG passes `expand_variadic = false`: a VARIADIC support function is matched by its array
        // parameter. A VARIADIC "any" aggregate hands its arguments on as they are.
        variadic_keyword: variadic != oids::ANY,
    };
    let resolved = match resolve_function(env, &call, &declared) {
        Ok(r) => r,
        Err(e) if e.sqlstate == SqlState::UNDEFINED_FUNCTION || e.sqlstate == SqlState::AMBIGUOUS_FUNCTION => {
            return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {} does not exist", sig())));
        }
        Err(e) => return Err(e),
    };
    let Some(cand) = cands.iter().find(|c| c.oid == resolved.oid) else {
        return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {} does not exist", sig())));
    };
    if cand.kind != pgarbor_types::catalog_data::ProcKind::Function || resolved.nvariadic > 0 || resolved.ndefaults_used > 0 {
        return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {} does not exist", sig())));
    }
    if cand.retset {
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("function {} returns a set", sig())));
    }
    if variadic == oids::ANY && cand.variadic != oids::ANY {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("function {} must accept VARIADIC ANY to be used in this aggregate", sig()),
        ));
    }
    let mut declared = cand.arg_types.clone();
    // enforce_generic_type_consistency(..., allow_poly = true): with concrete inputs the parameters
    // become the types they resolve to, which the inputs must reach without conversion.
    let concrete = !input.iter().any(|t| is_polymorphic(*t));
    if concrete && declared.iter().any(|t| is_polymorphic(*t)) {
        let resolved = pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(env, input, &declared, cand.ret);
        // A result type that nothing determines is the business of the code below.
        if let Ok((types, _)) = resolved {
            declared = types;
        }
    }
    let ret = if is_polymorphic(cand.ret) {
        if input.iter().any(|t| is_polymorphic(*t)) {
            // Polymorphic inputs keep a polymorphic result (resolved per call).
            let pos = declared.iter().position(|d| *d == cand.ret);
            match pos {
                Some(p) => input[p],
                None => cand.ret,
            }
        } else {
            pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(env, input, &cand.arg_types, cand.ret)?.1
        }
    } else {
        cand.ret
    };
    for (i, t) in input.iter().enumerate() {
        let d = declared.get(i).copied().unwrap_or(0);
        if !is_binary_coercible(env, *t, d)? {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("function {} requires run-time type coercion", func_signature(env, name, &declared)),
            ));
        }
    }
    Ok((cand.oid, ret))
}

impl<'a> CatalogTxn<'a> {
    /// A support function of a new aggregate, which its creator must be able to execute.
    fn lookup_agg_function(&mut self, env: &CatalogEnv, name: &QName, input: &[Oid], variadic: Oid) -> Result<(Oid, Oid)> {
        let found = lookup_agg_function(env, name, input, variadic)?;
        self.require_function_execute(found.0)?;
        Ok(found)
    }

    /// CREATE [OR REPLACE] AGGREGATE (`DefineAggregate` + `AggregateCreate`).
    pub fn create_aggregate(
        &mut self,
        or_replace: bool,
        name: &QName,
        args: Option<&AggArgsSpec>,
        defs: &[DefItem],
    ) -> Result<Oid> {
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        let cur = self.current_user();
        self.require_schema_create_for(cur, ns)?;

        let opts = self.parse_aggregate_defs(args, defs)?;

        // Input types.
        let inputs = helpers::resolve_agg_inputs(&env, args, opts.basetype.as_ref())?;
        for &t in &inputs.arg_types {
            self.require_type_usage(t)?;
        }

        let trans_types = self.validate_agg_types(&env, &opts, &inputs)?;
        let fns = self.resolve_agg_functions(&env, &opts, &inputs, trans_types.trans, trans_types.mtrans)?;

        // The argument types were checked above.
        for t in [trans_types.trans, trans_types.mtrans, fns.finaltype] {
            self.require_type_usage(t)?;
        }

        // ProcedureCreate.
        let target = ReplaceAggregateTarget {
            or_replace,
            ns,
            name,
            arg_types: &inputs.arg_types,
            finaltype: fns.finaltype,
            kind: opts.kind,
            num_direct: opts.num_direct,
        };
        let (existing, oid) = self.resolve_or_replace_aggregate(&env, &target)?;
        let func = Function {
            probin: None,
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: existing.as_ref().map(|f| f.owner).unwrap_or(cur),
            kind: FuncKind::Aggregate,
            language: LANG_INTERNAL,
            args: inputs.fargs,
            ret: fns.finaltype,
            retset: false,
            volatility: FuncVolatility::Immutable,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: trans_types.proparallel,
            cost: 1.0,
            rows: 0.0,
            body: "aggregate_dummy".to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: existing.as_ref().and_then(|f| f.acl.clone()),
            depends_on: Vec::new(),
            support: 0,
        };
        self.put(CatalogObject::Function(func))?;
        let def = AggregateDef {
            fnoid: oid,
            kind: opts.kind,
            num_direct_args: opts.num_direct as i16,
            transfn: fns.transfn_oid,
            finalfn: fns.finalfn_oid,
            combinefn: fns.combinefn_oid,
            serialfn: fns.serialfn_oid,
            deserialfn: fns.deserialfn_oid,
            mtransfn: fns.mtransfn_oid,
            minvtransfn: fns.minvtransfn_oid,
            mfinalfn: fns.mfinalfn_oid,
            finalextra: opts.finalextra,
            mfinalextra: opts.mfinalextra,
            finalmodify: opts.finalmodify,
            mfinalmodify: opts.mfinalmodify,
            sortop: fns.sortop_oid,
            transtype: trans_types.trans,
            transspace: opts.transspace,
            mtranstype: trans_types.mtrans,
            mtransspace: opts.mtransspace,
            initval: opts.initval,
            minitval: opts.minitval,
        };
        self.put_ext(ExtObject::Aggregate(def))?;
        if existing.is_none() {
            self.record_created(ObjectAddress::proc(oid));
        }
        Ok(oid)
    }
}

/// `func_strict`.
pub fn func_is_strict(env: &CatalogEnv, f: Oid) -> bool {
    if let Some(p) = pgarbor_types::catalog_data::builtin_proc(f) {
        return p.strict;
    }
    env.snapshot().function(f).is_some_and(|f| f.strict)
}

/// The `AggregateDef` of a user aggregate, or `None` for builtin / non-aggregate OIDs.
pub fn user_aggregate(env: &CatalogEnv, fnoid: Oid) -> Option<AggregateDef> {
    env.snapshot().aggregate_def(fnoid).cloned()
}
