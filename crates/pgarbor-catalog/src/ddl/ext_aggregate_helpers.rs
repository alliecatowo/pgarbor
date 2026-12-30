//! Helpers extracted from [`super::CatalogTxn::create_aggregate`].
use super::{is_polymorphic, typtype, BYTEA};
use crate::ddl::ext_operator::{
    def_bool, def_int32, def_qname, def_string, def_typename, resolve_tn, INVALID_FUNCTION_DEFINITION,
};
use crate::ddl::ext_spec::{AggArgsSpec, DefItem, QName};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::{ArgMode, ExtObject, FuncArg, FuncKind, Function, ObjectAddress};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::names::display_name;
use pgarbor_types::oids;
use pgarbor_types::resolve::polymorphic::undetermined_result_detail;

pub(super) struct ReplaceAggregateTarget<'a> {
    pub or_replace: bool,
    pub ns: Oid,
    pub name: &'a QName,
    pub arg_types: &'a [Oid],
    pub finaltype: Oid,
    pub kind: u8,
    pub num_direct: i32,
}

pub(super) struct AggDefOptions {
    pub(super) kind: u8,
    pub(super) num_direct: i32,
    pub(super) transfn: QName,
    pub(super) finalfn: Option<QName>,
    pub(super) combinefn: Option<QName>,
    pub(super) serialfn: Option<QName>,
    pub(super) deserialfn: Option<QName>,
    pub(super) mtransfn: Option<QName>,
    pub(super) minvtransfn: Option<QName>,
    pub(super) mfinalfn: Option<QName>,
    pub(super) finalextra: bool,
    pub(super) mfinalextra: bool,
    pub(super) finalmodify: u8,
    pub(super) mfinalmodify: u8,
    pub(super) sortop: Option<QName>,
    pub(super) basetype: Option<pgarbor_types::names::TypeName>,
    pub(super) transtype: pgarbor_types::names::TypeName,
    pub(super) mtranstype: Option<pgarbor_types::names::TypeName>,
    pub(super) transspace: i32,
    pub(super) mtransspace: i32,
    pub(super) initval: Option<String>,
    pub(super) minitval: Option<String>,
    pub(super) parallel: Option<String>,
}

pub(super) struct AggInputs {
    pub(super) fargs: Vec<FuncArg>,
    pub(super) arg_types: Vec<Oid>,
    pub(super) variadic: Oid,
    pub(super) num_args: i32,
}

pub(super) struct AggTransTypes {
    pub(super) trans: Oid,
    pub(super) mtrans: Oid,
    pub(super) proparallel: u8,
}

pub(super) struct ResolvedAggFuncs {
    pub(super) transfn_oid: Oid,
    pub(super) mtransfn_oid: Oid,
    pub(super) minvtransfn_oid: Oid,
    pub(super) finalfn_oid: Oid,
    pub(super) finaltype: Oid,
    pub(super) combinefn_oid: Oid,
    pub(super) serialfn_oid: Oid,
    pub(super) deserialfn_oid: Oid,
    pub(super) mfinalfn_oid: Oid,
    pub(super) sortop_oid: Oid,
}

pub(super) fn invalid_agg_def(msg: &str) -> PgError {
    PgError::new(INVALID_FUNCTION_DEFINITION, msg.to_string())
}

pub(super) fn resolve_agg_inputs(
    env: &CatalogEnv,
    args: Option<&AggArgsSpec>,
    basetype: Option<&pgarbor_types::names::TypeName>,
) -> Result<AggInputs> {
    let e = |m: &str| Err(invalid_agg_def(m));
    let mut fargs: Vec<FuncArg> = Vec::new();
    let mut variadic: Oid = 0;
    let arg_types: Vec<Oid> = match args {
        None => {
            let Some(bt) = basetype else { return e("aggregate input type must be specified") };
            if bt.schema.is_none() && bt.name.eq_ignore_ascii_case("any") && bt.array_dims == 0 {
                Vec::new()
            } else {
                let t = resolve_tn(env, bt)?;
                fargs.push(FuncArg { name: String::new(), type_oid: t, mode: ArgMode::In, default: None });
                vec![t]
            }
        }
        Some(a) => {
            if basetype.is_some() {
                return e("basetype is redundant with aggregate input type specification");
            }
            let mut v = Vec::new();
            for (i, x) in a.args.iter().enumerate() {
                let t = resolve_tn(env, &x.ty)?;
                let mode = if x.mode == b'v' { ArgMode::Variadic } else { ArgMode::In };
                if mode == ArgMode::Variadic {
                    if i + 1 != a.args.len() {
                        return e("VARIADIC parameter must be the last input parameter");
                    }
                    variadic = if t == oids::ANY {
                        oids::ANY
                    } else if t == oids::ANYARRAY {
                        oids::ANYELEMENT
                    } else if t == oids::ANYCOMPATIBLEARRAY {
                        oids::ANYCOMPATIBLE
                    } else {
                        match pgarbor_types::registry::element_type_of(env, t) {
                            Some(el) => el,
                            None => return e("VARIADIC parameter must be an array"),
                        }
                    };
                }
                if t == oids::VOID || typtype(env, t) == b'p' && t == 2249 {
                    // PG: "SQL function cannot accept shell type" etc. are not reachable here.
                }
                fargs.push(FuncArg { name: x.name.clone(), type_oid: t, mode, default: None });
                v.push(t);
            }
            v
        }
    };
    let num_args = arg_types.len() as i32;
    Ok(AggInputs { fargs, arg_types, variadic, num_args })
}

impl<'a> CatalogTxn<'a> {
    pub(super) fn parse_aggregate_defs(&mut self, args: Option<&AggArgsSpec>, defs: &[DefItem]) -> Result<AggDefOptions> {
        let mut kind = b'n';
        let mut num_direct: i32 = 0;
        if let Some(a) = args
            && a.order_by_at >= 0 {
                kind = b'o';
                num_direct = a.order_by_at;
            }
        let mut transfn: Option<QName> = None;
        let mut finalfn: Option<QName> = None;
        let mut combinefn: Option<QName> = None;
        let mut serialfn: Option<QName> = None;
        let mut deserialfn: Option<QName> = None;
        let mut mtransfn: Option<QName> = None;
        let mut minvtransfn: Option<QName> = None;
        let mut mfinalfn: Option<QName> = None;
        let mut finalextra = false;
        let mut mfinalextra = false;
        let mut finalmodify: u8 = 0;
        let mut mfinalmodify: u8 = 0;
        let mut sortop: Option<QName> = None;
        let mut basetype: Option<pgarbor_types::names::TypeName> = None;
        let mut transtype: Option<pgarbor_types::names::TypeName> = None;
        let mut mtranstype: Option<pgarbor_types::names::TypeName> = None;
        let mut transspace = 0i32;
        let mut mtransspace = 0i32;
        let mut initval: Option<String> = None;
        let mut minitval: Option<String> = None;
        let mut parallel: Option<String> = None;
        let modify = |d: &DefItem| -> Result<u8> {
            let v = def_string(d)?;
            match v.as_str() {
                "read_only" => Ok(b'r'),
                "shareable" => Ok(b's'),
                "read_write" => Ok(b'w'),
                _ => Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("parameter \"{}\" must be READ_ONLY, SHAREABLE, or READ_WRITE", d.name),
                )),
            }
        };
        for d in defs {
            match d.name.as_str() {
                "sfunc" | "sfunc1" => transfn = Some(def_qname(d)?),
                "finalfunc" => finalfn = Some(def_qname(d)?),
                "combinefunc" => combinefn = Some(def_qname(d)?),
                "serialfunc" => serialfn = Some(def_qname(d)?),
                "deserialfunc" => deserialfn = Some(def_qname(d)?),
                "msfunc" => mtransfn = Some(def_qname(d)?),
                "minvfunc" => minvtransfn = Some(def_qname(d)?),
                "mfinalfunc" => mfinalfn = Some(def_qname(d)?),
                "finalfunc_extra" => finalextra = def_bool(d)?,
                "mfinalfunc_extra" => mfinalextra = def_bool(d)?,
                "finalfunc_modify" => finalmodify = modify(d)?,
                "mfinalfunc_modify" => mfinalmodify = modify(d)?,
                "sortop" => sortop = Some(def_qname(d)?),
                "basetype" => basetype = Some(def_typename(d)?.0),
                "hypothetical" => {
                    if def_bool(d)? {
                        if kind == b'n' {
                            return Err(invalid_agg_def("only ordered-set aggregates can be hypothetical"));
                        }
                        kind = b'h';
                    }
                }
                "stype" | "stype1" => transtype = Some(def_typename(d)?.0),
                "sspace" => transspace = def_int32(d)?,
                "mstype" => mtranstype = Some(def_typename(d)?.0),
                "msspace" => mtransspace = def_int32(d)?,
                "initcond" | "initcond1" => initval = Some(def_string(d)?),
                "minitcond" => minitval = Some(def_string(d)?),
                "parallel" => parallel = Some(def_string(d)?),
                other => self.notice(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("aggregate attribute \"{other}\" not recognized"))
                        .with_severity(Severity::Warning),
                ),
            }
        }
        let e = |m: &str| Err(invalid_agg_def(m));
        let Some(transtype) = transtype else { return e("aggregate stype must be specified") };
        let Some(transfn) = transfn else { return e("aggregate sfunc must be specified") };
        if mtranstype.is_some() {
            if mtransfn.is_none() {
                return e("aggregate msfunc must be specified when mstype is specified");
            }
            if minvtransfn.is_none() {
                return e("aggregate minvfunc must be specified when mstype is specified");
            }
        } else {
            if mtransfn.is_some() {
                return e("aggregate msfunc must not be specified without mstype");
            }
            if minvtransfn.is_some() {
                return e("aggregate minvfunc must not be specified without mstype");
            }
            if mfinalfn.is_some() {
                return e("aggregate mfinalfunc must not be specified without mstype");
            }
            if mtransspace != 0 {
                return e("aggregate msspace must not be specified without mstype");
            }
            if minitval.is_some() {
                return e("aggregate minitcond must not be specified without mstype");
            }
        }
        if finalmodify == 0 {
            finalmodify = if kind == b'n' { b'r' } else { b'w' };
        }
        if mfinalmodify == 0 {
            mfinalmodify = if kind == b'n' { b'r' } else { b'w' };
        }
        Ok(AggDefOptions {
            kind,
            num_direct,
            transfn,
            finalfn,
            combinefn,
            serialfn,
            deserialfn,
            mtransfn,
            minvtransfn,
            mfinalfn,
            finalextra,
            mfinalextra,
            finalmodify,
            mfinalmodify,
            sortop,
            basetype,
            transtype,
            mtranstype,
            transspace,
            mtransspace,
            initval,
            minitval,
            parallel,
        })
    }

    pub(super) fn validate_agg_types(
        &mut self,
        env: &CatalogEnv,
        opts: &AggDefOptions,
        inputs: &AggInputs,
    ) -> Result<AggTransTypes> {
        let e = |m: &str| Err(invalid_agg_def(m));
        let trans = resolve_tn(env, &opts.transtype)?;
        let is_superuser = self.current_is_superuser_ext()?;
        if typtype(env, trans) == b'p' && !is_polymorphic(trans) && !(trans == oids::INTERNAL && is_superuser) {
            return Err(PgError::new(
                INVALID_FUNCTION_DEFINITION,
                format!("aggregate transition data type cannot be {}", display_name(env, trans)),
            ));
        }
        match (&opts.serialfn, &opts.deserialfn) {
            (Some(_), Some(_)) => {
                if trans != oids::INTERNAL {
                    return e("serialization functions may be specified only when the aggregate transition data type is internal");
                }
            }
            (None, None) => {}
            _ => return e("must specify both or neither of serialization and deserialization functions"),
        }
        let mtrans = match &opts.mtranstype {
            Some(t) => {
                let m = resolve_tn(env, t)?;
                if typtype(env, m) == b'p' && !is_polymorphic(m) && !(m == oids::INTERNAL && is_superuser) {
                    return Err(PgError::new(
                        INVALID_FUNCTION_DEFINITION,
                        format!("aggregate transition data type cannot be {}", display_name(env, m)),
                    ));
                }
                m
            }
            None => 0,
        };
        // Initial values must be valid input of the transition type.
        let io = pgarbor_types::IoConfig::default();
        let check_init = |v: &Option<String>, t: Oid| -> Result<()> {
            if let Some(s) = v
                && typtype(env, t) != b'p' {
                    let ctx = pgarbor_types::context::IoCtx::new(env, &io);
                    pgarbor_types::io::input(&ctx, pgarbor_types::TypeId::new(t, -1), s)?;
                }
            Ok(())
        };
        check_init(&opts.initval, trans)?;
        if mtrans != 0 {
            check_init(&opts.minitval, mtrans)?;
        }
        let proparallel = match opts.parallel.as_deref() {
            None | Some("unsafe") => b'u',
            Some("safe") => b's',
            Some("restricted") => b'r',
            Some(_) => {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE"))
            }
        };

        // AggregateCreate.
        if inputs.num_args > 100 - 1 {
            return Err(PgError::new(SqlState(*b"54023"), "aggregates cannot have more than 99 arguments"));
        }
        if let Some(d) = undetermined_result_detail(trans, &inputs.arg_types) {
            return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "cannot determine transition data type").with_detail(d));
        }
        if mtrans != 0
            && let Some(d) = undetermined_result_detail(mtrans, &inputs.arg_types) {
                return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "cannot determine transition data type").with_detail(d));
            }
        if opts.kind != b'n' && inputs.variadic != 0 && inputs.variadic != oids::ANY {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "a variadic ordered-set aggregate must use VARIADIC type ANY",
            ));
        }
        if opts.kind == b'h' && opts.num_direct < inputs.num_args {
            let n_agg = inputs.num_args - opts.num_direct;
            let nd = opts.num_direct as usize;
            let na = n_agg as usize;
            if inputs.variadic != 0
                || opts.num_direct < n_agg
                || inputs.arg_types[nd - na..nd] != inputs.arg_types[nd..]
            {
                return e("a hypothetical-set aggregate must have direct arguments matching its aggregated arguments");
            }
        }
        Ok(AggTransTypes { trans, mtrans, proparallel })
    }

    pub(super) fn resolve_agg_functions(
        &mut self,
        env: &CatalogEnv,
        opts: &AggDefOptions,
        inputs: &AggInputs,
        trans: Oid,
        mtrans: Oid,
    ) -> Result<ResolvedAggFuncs> {
        let e = |m: &str| Err(invalid_agg_def(m));
        let arg_types = &inputs.arg_types;
        let num_args = inputs.num_args;
        let num_direct = opts.num_direct;
        let variadic = inputs.variadic;
        // transfn
        let mut fn_args: Vec<Oid> = vec![trans];
        if opts.kind != b'n' {
            if num_direct < num_args {
                fn_args.extend_from_slice(&arg_types[num_direct as usize..]);
            } else {
                fn_args.push(*arg_types.last().unwrap_or(&oids::ANY));
            }
        } else {
            fn_args.extend_from_slice(arg_types);
        }
        let (transfn_oid, rettype) = self.lookup_agg_function(env, &opts.transfn, &fn_args, variadic)?;
        if rettype != trans {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("return type of transition function {} is not {}", opts.transfn.display(), display_name(env, trans)),
            ));
        }
        if super::func_is_strict(env, transfn_oid) && opts.initval.is_none() {
            let first_ok = match arg_types.first() {
                Some(a) => is_binary_coercible(env, *a, trans)?,
                None => false,
            };
            if !first_ok {
                return e("must not omit initial value when transition function is strict and transition type is not compatible with input type");
            }
        }
        let mut mtransfn_oid = 0;
        let mut mtrans_strict = false;
        if let Some(m) = &opts.mtransfn {
            let mut a = fn_args.clone();
            a[0] = mtrans;
            let (o, r) = self.lookup_agg_function(env, m, &a, variadic)?;
            if r != mtrans {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("return type of transition function {} is not {}", m.display(), display_name(env, mtrans)),
                ));
            }
            mtrans_strict = super::func_is_strict(env, o);
            if mtrans_strict && opts.minitval.is_none() {
                let first_ok = match arg_types.first() {
                    Some(x) => is_binary_coercible(env, *x, mtrans)?,
                    None => false,
                };
                if !first_ok {
                    return e("must not omit initial value when transition function is strict and transition type is not compatible with input type");
                }
            }
            mtransfn_oid = o;
        }
        let mut minvtransfn_oid = 0;
        if let Some(m) = &opts.minvtransfn {
            let mut a = fn_args.clone();
            a[0] = mtrans;
            let (o, r) = self.lookup_agg_function(env, m, &a, variadic)?;
            if r != mtrans {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!(
                        "return type of inverse transition function {} is not {}",
                        m.display(),
                        display_name(env, mtrans)
                    ),
                ));
            }
            if super::func_is_strict(env, o) != mtrans_strict {
                return e("strictness of aggregate's forward and inverse transition functions must match");
            }
            minvtransfn_oid = o;
        }
        let final_args = |state: Oid, extra: bool| -> (Vec<Oid>, Oid) {
            let mut a = vec![state];
            a.extend_from_slice(arg_types);
            let n = if extra { num_args + 1 } else { num_direct + 1 };
            a.truncate(n as usize);
            let v = if !extra && num_direct < num_args { 0 } else { variadic };
            (a, v)
        };
        let mut finalfn_oid = 0;
        let finaltype = match &opts.finalfn {
            Some(f) => {
                let (a, v) = final_args(trans, opts.finalextra);
                let (o, r) = self.lookup_agg_function(env, f, &a, v)?;
                if opts.finalextra && super::func_is_strict(env, o) {
                    return e("final function with extra arguments must not be declared STRICT");
                }
                finalfn_oid = o;
                r
            }
            None => trans,
        };
        let mut combinefn_oid = 0;
        if let Some(c) = &opts.combinefn {
            let (o, r) = self.lookup_agg_function(env, c, &[trans, trans], 0)?;
            if r != trans {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("return type of combine function {} is not {}", c.display(), display_name(env, trans)),
                ));
            }
            if trans == oids::INTERNAL && super::func_is_strict(env, o) {
                return e("combine function with transition type internal must not be declared STRICT");
            }
            combinefn_oid = o;
        }
        let mut serialfn_oid = 0;
        if let Some(s) = &opts.serialfn {
            let (o, r) = self.lookup_agg_function(env, s, &[oids::INTERNAL], 0)?;
            if r != BYTEA {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("return type of serialization function {} is not bytea", s.display()),
                ));
            }
            serialfn_oid = o;
        }
        let mut deserialfn_oid = 0;
        if let Some(s) = &opts.deserialfn {
            let (o, r) = self.lookup_agg_function(env, s, &[BYTEA, oids::INTERNAL], 0)?;
            if r != oids::INTERNAL {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("return type of deserialization function {} is not internal", s.display()),
                ));
            }
            deserialfn_oid = o;
        }
        if let Some(d) = undetermined_result_detail(finaltype, arg_types) {
            return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot determine result data type").with_detail(d));
        }
        if finaltype == oids::INTERNAL && !arg_types.contains(&oids::INTERNAL) {
            return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "unsafe use of pseudo-type \"internal\"")
                .with_detail("A result of type internal requires at least one input of type internal."));
        }
        let mut mfinalfn_oid = 0;
        if mtrans != 0 {
            let r = match &opts.mfinalfn {
                Some(f) => {
                    let (a, v) = final_args(mtrans, opts.mfinalextra);
                    let (o, r) = self.lookup_agg_function(env, f, &a, v)?;
                    if opts.mfinalextra && super::func_is_strict(env, o) {
                        return e("final function with extra arguments must not be declared STRICT");
                    }
                    mfinalfn_oid = o;
                    r
                }
                None => mtrans,
            };
            if r != finaltype {
                return Err(PgError::new(
                    INVALID_FUNCTION_DEFINITION,
                    format!(
                        "moving-aggregate implementation returns type {}, but plain implementation returns type {}",
                        display_name(env, r),
                        display_name(env, finaltype)
                    ),
                ));
            }
        }
        let mut sortop_oid = 0;
        if let Some(s) = &opts.sortop {
            if num_args != 1 {
                return e("sort operator can only be specified for single-argument aggregates");
            }
            let t = arg_types[0];
            sortop_oid = match env.lookup_operator(s.schema.as_deref(), &s.name, t, t)? {
                Some(o) => o,
                None => {
                    return Err(PgError::new(
                        SqlState::UNDEFINED_FUNCTION,
                        format!("operator does not exist: {}", crate::ddl::ext_operator::op_signature(env, s, t, t)),
                    ))
                }
            };
        }
        Ok(ResolvedAggFuncs {
            transfn_oid,
            mtransfn_oid,
            minvtransfn_oid,
            finalfn_oid,
            finaltype,
            combinefn_oid,
            serialfn_oid,
            deserialfn_oid,
            mfinalfn_oid,
            sortop_oid,
        })
    }

    pub(super) fn resolve_or_replace_aggregate(
        &mut self,
        env: &CatalogEnv,
        target: &ReplaceAggregateTarget<'_>,
    ) -> Result<(Option<Function>, Oid)> {
        let ReplaceAggregateTarget { or_replace, ns, name, arg_types, finaltype, kind, num_direct } = *target;
        let existing: Option<Function> = self
            .snapshot()?
            .functions_in_namespace(ns, &name.name)
            .into_iter()
            .find(|g| g.in_arg_types() == arg_types)
            .cloned();
        let old_agg = existing.as_ref().and_then(|f| self.data().ext.get(&f.oid).cloned());
        let oid = match &existing {
            Some(old) => {
                if !or_replace {
                    return Err(errors::function_already_exists(&name.name));
                }
                self.require_owner(&ObjectAddress::proc(old.oid))?;
                if old.kind != FuncKind::Aggregate {
                    let detail = match old.kind {
                        FuncKind::Function => "is a function.",
                        FuncKind::Procedure => "is a procedure.",
                        FuncKind::Window => "is a window function.",
                        FuncKind::Aggregate => "is an aggregate function.",
                    };
                    return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot change routine kind")
                        .with_detail(format!("\"{}\" {detail}", name.name)));
                }
                if old.ret != finaltype || old.retset {
                    let sig = crate::ddl::function::format_signature(env, old.namespace, &old.name, &old.in_arg_types(), false)?;
                    return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "cannot change return type of existing function")
                        .with_hint(format!("Use DROP AGGREGATE {sig} first.")));
                }
                if let Some(ExtObject::Aggregate(oa)) = &old_agg {
                    if oa.kind != kind {
                        let detail = match oa.kind {
                            b'n' => format!("\"{}\" is an ordinary aggregate function.", name.name),
                            b'o' => format!("\"{}\" is an ordered-set aggregate.", name.name),
                            _ => format!("\"{}\" is a hypothetical-set aggregate.", name.name),
                        };
                        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot change routine kind").with_detail(detail));
                    }
                    if oa.num_direct_args as i32 != num_direct {
                        return Err(invalid_agg_def("cannot change number of direct arguments of an aggregate function"));
                    }
                }
                old.oid
            }
            None => self.new_oid()?,
        };
        Ok((existing, oid))
    }
}
