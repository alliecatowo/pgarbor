//! Access-method properties and member type/signature validation for operator families and classes.
use super::*;

/// Index AM properties used by the opclass commands (PG `IndexAmRoutine`).
pub(super) struct AmProps {
    pub(super) strategies: i32,
    pub(super) support: i32,
    opts_proc: i32,
    can_order: bool,
    can_order_by_op: bool,
    can_hash: bool,
    pub(super) storage: bool,
}

fn am_props(am: Oid) -> Option<AmProps> {
    Some(match am {
        403 => AmProps { strategies: 5, support: 6, opts_proc: 5, can_order: true, can_order_by_op: false, can_hash: false, storage: false },
        405 => AmProps { strategies: 1, support: 3, opts_proc: 3, can_order: false, can_order_by_op: false, can_hash: true, storage: false },
        783 => AmProps { strategies: 0, support: 12, opts_proc: 10, can_order: false, can_order_by_op: true, can_hash: false, storage: true },
        2742 => AmProps { strategies: 0, support: 7, opts_proc: 7, can_order: false, can_order_by_op: false, can_hash: false, storage: true },
        3580 => AmProps { strategies: 0, support: 15, opts_proc: 5, can_order: false, can_order_by_op: false, can_hash: false, storage: true },
        4000 => AmProps { strategies: 0, support: 7, opts_proc: 7, can_order: false, can_order_by_op: true, can_hash: false, storage: true },
        _ => return None,
    })
}

/// The builtin access method `am` works as: a user method is the one its handler implements.
pub(super) fn base_am(env: &CatalogEnv, am: Oid) -> Oid {
    crate::index_am::method_of(env, am).map_or(am, |m| m.am_oid())
}

pub(super) fn props_of(env: &CatalogEnv, am: Oid) -> Option<AmProps> {
    if crate::index_am::is_bloom_am(env, am) {
        // PG `contrib/bloom/blutils.c`: 1 strategy (`=`), 2 support procs (1=hash, 2=options).
        return Some(AmProps {
            strategies: 1,
            support: 2,
            opts_proc: 2,
            can_order: false,
            can_order_by_op: false,
            can_hash: true,
            storage: false,
        });
    }
    am_props(base_am(env, am))
}

/// One pending pg_amop / pg_amproc member (PG `OpFamilyMember`).
#[derive(Clone, Debug)]
pub(super) struct Member {
    pub(super) is_func: bool,
    pub(super) object: Oid,
    pub(super) number: i32,
    pub(super) lefttype: Oid,
    pub(super) righttype: Oid,
    pub(super) sortfamily: Oid,
    /// Hard (internal) dependency on this opclass; 0 = soft dependency on the family.
    pub(super) opclass: Oid,
}

pub(super) fn invalid_def(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_OBJECT_DEFINITION, msg)
}

pub(super) fn type_name(env: &CatalogEnv, t: Oid) -> String {
    display_name(env, t)
}

/// `addFamilyMember`.
pub(super) fn add_member(env: &CatalogEnv, list: &mut Vec<Member>, m: Member) -> Result<()> {
    if list.iter().any(|o| o.number == m.number && o.lefttype == m.lefttype && o.righttype == m.righttype) {
        let what = if m.is_func { "function" } else { "operator" };
        return Err(invalid_def(format!(
            "{what} number {} for ({},{}) appears more than once",
            m.number,
            type_name(env, m.lefttype),
            type_name(env, m.righttype)
        )));
    }
    list.push(m);
    Ok(())
}

/// `processTypesSpec`.
pub(super) fn types_spec(env: &CatalogEnv, args: &[OperArgType]) -> Result<(Oid, Oid)> {
    let first = match args.first() {
        Some(Some(t)) => resolve_tn(env, t)?,
        _ => return Err(PgError::new(SqlState::SYNTAX_ERROR, "one or two argument types must be specified")),
    };
    let second = match args.get(1) {
        Some(Some(t)) => resolve_tn(env, t)?,
        Some(None) => 0,
        None => first,
    };
    if args.len() > 2 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "one or two argument types must be specified"));
    }
    Ok((first, second))
}

/// `assignOperTypes`.
pub(super) fn assign_oper_types(env: &CatalogEnv, m: &mut Member, am: Oid, props: &AmProps) -> Result<()> {
    let info = env.operator_info(m.object).ok_or_else(|| errors::cache_lookup_failed("operator", m.object))?;
    if info.kind != b'b' {
        return Err(invalid_def("index operators must be binary"));
    }
    if m.sortfamily != 0 {
        if !props.can_order_by_op {
            return Err(invalid_def(format!(
                "access method \"{}\" does not support ordering operators",
                env.access_method_display_name(am).unwrap_or_default()
            )));
        }
    } else if info.result != oids::BOOL {
        return Err(invalid_def("index search operators must return boolean"));
    }
    if m.lefttype == 0 {
        m.lefttype = info.left;
    }
    if m.righttype == 0 {
        m.righttype = info.right;
    }
    Ok(())
}

fn proc_sig(env: &CatalogEnv, f: Oid) -> Option<(Vec<Oid>, Oid)> {
    if let Some(p) = pgarbor_types::catalog_data::builtin_proc(f) {
        return Some((p.arg_types.to_vec(), p.ret));
    }
    env.snapshot().function(f).map(|f| (f.in_arg_types(), f.ret))
}

/// `assignProcTypes`.
pub(super) fn assign_proc_types(env: &CatalogEnv, m: &mut Member, typeoid: Oid, props: &AmProps) -> Result<()> {
    let (args, ret) = proc_sig(env, m.object).ok_or_else(|| errors::cache_lookup_failed("function", m.object))?;
    if m.number == props.opts_proc {
        if typeoid != 0 {
            if (m.lefttype != 0 && m.lefttype != typeoid) || (m.righttype != 0 && m.righttype != typeoid) {
                return Err(invalid_def(
                    "associated data types for operator class options parsing functions must match opclass input type",
                ));
            }
        } else if m.lefttype != m.righttype {
            return Err(invalid_def(
                "left and right associated data types for operator class options parsing functions must match",
            ));
        }
        if ret != oids::VOID || args.len() != 1 || args[0] != oids::INTERNAL {
            return Err(invalid_def("invalid operator class options parsing function")
                .with_hint("Valid signature of operator class options parsing function is (internal) RETURNS void."));
        }
    } else if props.can_order {
        match m.number {
            1 => {
                if args.len() != 2 {
                    return Err(invalid_def("ordering comparison functions must have two arguments"));
                }
                if ret != oids::INT4 {
                    return Err(invalid_def("ordering comparison functions must return integer"));
                }
                if m.lefttype == 0 {
                    m.lefttype = args[0];
                }
                if m.righttype == 0 {
                    m.righttype = args[1];
                }
            }
            2 => {
                if args.len() != 1 || args[0] != oids::INTERNAL {
                    return Err(invalid_def("ordering sort support functions must accept type \"internal\""));
                }
                if ret != oids::VOID {
                    return Err(invalid_def("ordering sort support functions must return void"));
                }
            }
            3 => {
                if args.len() != 5 {
                    return Err(invalid_def("ordering in_range functions must have five arguments"));
                }
                if ret != oids::BOOL {
                    return Err(invalid_def("ordering in_range functions must return boolean"));
                }
                if m.lefttype == 0 {
                    m.lefttype = args[0];
                }
                if m.righttype == 0 {
                    m.righttype = args[2];
                }
            }
            4 => {
                if args.len() != 1 {
                    return Err(invalid_def("ordering equal image functions must have one argument"));
                }
                if ret != oids::BOOL {
                    return Err(invalid_def("ordering equal image functions must return boolean"));
                }
                if m.lefttype != m.righttype {
                    return Err(invalid_def("ordering equal image functions must not be cross-type"));
                }
            }
            6 => {
                if args.len() != 1 || args[0] != oids::INTERNAL {
                    return Err(invalid_def("btree skip support functions must accept type \"internal\""));
                }
                if ret != oids::VOID {
                    return Err(invalid_def("btree skip support functions must return void"));
                }
                if m.lefttype != m.righttype {
                    return Err(invalid_def("btree skip support functions must not be cross-type"));
                }
            }
            _ => {}
        }
    } else if props.can_hash {
        if m.number == 1 {
            if args.len() != 1 {
                return Err(invalid_def("hash function 1 must have one argument"));
            }
            if ret != oids::INT4 {
                return Err(invalid_def("hash function 1 must return integer"));
            }
        } else if m.number == 2 {
            if args.len() != 2 {
                return Err(invalid_def("hash function 2 must have two arguments"));
            }
            if ret != INT8 {
                return Err(invalid_def("hash function 2 must return bigint"));
            }
        }
        if m.lefttype == 0 {
            m.lefttype = args.first().copied().unwrap_or(0);
        }
        if m.righttype == 0 {
            m.righttype = args.first().copied().unwrap_or(0);
        }
    }
    if m.lefttype == 0 {
        m.lefttype = typeoid;
    }
    if m.righttype == 0 {
        m.righttype = typeoid;
    }
    if m.lefttype == 0 || m.righttype == 0 {
        return Err(invalid_def("associated data types must be specified for index support function"));
    }
    Ok(())
}

/// `LookupFuncWithArgs(OBJECT_FUNCTION, ...)` for opclass FUNCTION items.
pub(super) fn lookup_support_func(env: &CatalogEnv, f: &FuncRef) -> Result<Oid> {
    match &f.args {
        Some(args) => {
            let mut types = Vec::with_capacity(args.len());
            for a in args {
                types.push(resolve_tn(env, a)?);
            }
            Ok(lookup_func_exact(env, &f.name, &types, false)?.unwrap_or(0))
        }
        None => {
            let cands = env.function_candidates(f.name.schema.as_deref(), &f.name.name)?;
            match cands.as_slice() {
                [] => Err(errors::no_function_named("function", &f.name.display())),
                [one] => Ok(one.oid),
                _ => Err(errors::function_name_not_unique(&f.name.display())),
            }
        }
    }
}
