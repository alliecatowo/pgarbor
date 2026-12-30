//! CREATE / ALTER / DROP OPERATOR (amendment pgarbor-catalog-09) and the option helpers shared by
//! the other DefineStmt-style commands. PG sources: `commands/operatorcmds.c` (`DefineOperator`,
//! `AlterOperator`, `ValidateRestrictionEstimator`, `ValidateJoinEstimator`,
//! `ValidateOperatorReference`), `catalog/pg_operator.c` (`OperatorCreate`, `OperatorShellMake`,
//! `OperatorUpd`, `validOperatorName`, `OperatorValidateParams`), `commands/define.c`
//! (`defGetQualifiedName`, `defGetTypeName`, `defGetBoolean`), `parser/parse_oper.c`
//! (`LookupOperWithArgs`, `op_signature_string`), `parser/parse_func.c` (`LookupFuncName`).
use crate::ownership::Written;
use crate::ddl::ext_spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use crate::ext::OperInfo;
use crate::model::*;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::names::{display_name, resolve_type_name, TypeName};
use pgarbor_types::oids;

/// 42P13 invalid_function_definition.
pub const INVALID_FUNCTION_DEFINITION: SqlState = SqlState(*b"42P13");

// ------------------------------------------------------------------ define.c helpers

/// `defGetQualifiedName`.
pub fn def_qname(d: &DefItem) -> Result<QName> {
    match &d.value {
        None => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a parameter", d.name))),
        Some(DefVal::Type { qname: Some(q), .. }) => Ok(q.clone()),
        Some(DefVal::Type { tn, .. }) => Ok(QName { schema: tn.schema.clone(), name: tn.name.clone() }),
        Some(DefVal::Oper(q)) => Ok(q.clone()),
        Some(DefVal::Str(s)) => Ok(QName { schema: None, name: s.clone() }),
        Some(DefVal::Number(_)) => {
            Err(PgError::new(SqlState::SYNTAX_ERROR, format!("argument of {} must be a name", d.name)))
        }
    }
}

/// `defGetTypeName` (with the SETOF flag).
pub fn def_typename(d: &DefItem) -> Result<(TypeName, bool)> {
    match &d.value {
        None => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a parameter", d.name))),
        Some(DefVal::Type { tn, setof, .. }) => Ok((tn.clone(), *setof)),
        Some(DefVal::Str(s)) => Ok((TypeName { name: s.clone(), quoted: true, ..Default::default() }, false)),
        Some(_) => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("argument of {} must be a type name", d.name))),
    }
}

/// `defGetBoolean`.
pub fn def_bool(d: &DefItem) -> Result<bool> {
    let bad = || PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a Boolean value", d.name));
    match &d.value {
        None => Ok(true),
        Some(DefVal::Number(n)) => match n.as_str() {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err(bad()),
        },
        Some(DefVal::Str(s)) => parse_bool_word(s).ok_or_else(bad),
        Some(DefVal::Type { tn, .. }) if tn.schema.is_none() && tn.typmods.is_empty() && tn.array_dims == 0 => {
            parse_bool_word(&tn.name).ok_or_else(bad)
        }
        Some(_) => Err(bad()),
    }
}

fn parse_bool_word(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "on" => Some(true),
        "false" | "off" => Some(false),
        _ => None,
    }
}

/// `defGetString`.
pub fn def_string(d: &DefItem) -> Result<String> {
    match &d.value {
        None => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a parameter", d.name))),
        Some(DefVal::Str(s)) | Some(DefVal::Number(s)) => Ok(s.clone()),
        Some(DefVal::Type { tn, qname, .. }) => Ok(match qname {
            Some(q) => q.display(),
            None => tn.name.clone(),
        }),
        Some(DefVal::Oper(q)) => Ok(q.display()),
    }
}

/// `defGetInt32`.
pub fn def_int32(d: &DefItem) -> Result<i32> {
    match &d.value {
        None => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires an integer value", d.name))),
        Some(DefVal::Number(n)) => n
            .parse::<i32>()
            .map_err(|_| PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires an integer value", d.name))),
        Some(_) => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires an integer value", d.name))),
    }
}

/// `typenameTypeId(NULL, tn)`.
pub fn resolve_tn(env: &CatalogEnv, tn: &TypeName) -> Result<Oid> {
    resolve_type_name(env, tn).map(|t| t.oid)
}

/// PG `func_signature_string`: `name(type, type)`.
pub fn func_signature(env: &CatalogEnv, name: &QName, args: &[Oid]) -> String {
    let types: Vec<String> = args.iter().map(|t| display_name(env, *t)).collect();
    format!("{}({})", name.display(), types.join(", "))
}

/// PG `LookupFuncName(names, nargs, argtypes, missing_ok)`: exact argument types; 42883
/// `function f(integer) does not exist` (3F000 for a missing schema). With `missing_ok` a missing
/// function (but not a missing schema) is `Ok(None)`.
pub fn lookup_func_exact(env: &CatalogEnv, name: &QName, args: &[Oid], missing_ok: bool) -> Result<Option<Oid>> {
    let cands = env.function_candidates(name.schema.as_deref(), &name.name)?;
    if let Some(c) = cands.iter().find(|c| c.arg_types.as_slice() == args && c.kind != pgarbor_types::catalog_data::ProcKind::Procedure) {
        return Ok(Some(c.oid));
    }
    if missing_ok {
        return Ok(None);
    }
    Err(errors::function_does_not_exist(&func_signature(env, name, args)))
}

/// PG `LookupFuncWithArgs(OBJECT_FUNCTION, ..)`: a function by its argument types, or by its name
/// alone when it is unique (42883 / 42725). A procedure is 42809 `p(integer) is not a function`.
pub fn lookup_func_ref(env: &CatalogEnv, f: &FuncRef) -> Result<Oid> {
    use pgarbor_types::catalog_data::ProcKind;
    let cands = env.function_candidates(f.name.schema.as_deref(), &f.name.name)?;
    let Some(args) = &f.args else {
        return match cands.as_slice() {
            [] => Err(errors::no_function_named("function", &f.name.display())),
            [one] if one.kind == ProcKind::Procedure => {
                Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{} is not a function", f.name.display())))
            }
            [one] => Ok(one.oid),
            _ => Err(errors::function_name_not_unique(&f.name.display())),
        };
    };
    let types = args.iter().map(|a| resolve_tn(env, a)).collect::<Result<Vec<Oid>>>()?;
    match cands.iter().find(|c| c.arg_types == types) {
        Some(c) if c.kind == ProcKind::Procedure => {
            Err(errors::wrong_routine_kind(&func_signature(env, &f.name, &types), "function"))
        }
        Some(c) => Ok(c.oid),
        None => Err(errors::function_does_not_exist(&func_signature(env, &f.name, &types))),
    }
}

/// Return type of a builtin or user function.
pub fn func_rettype(env: &CatalogEnv, f: Oid) -> Oid {
    if let Some(p) = pgarbor_types::catalog_data::builtin_proc(f) {
        return p.ret;
    }
    env.snapshot().function(f).map(|f| f.ret).unwrap_or(0)
}

/// PG `op_signature_string`.
pub fn op_signature(env: &CatalogEnv, name: &QName, left: Oid, right: Oid) -> String {
    let mut s = String::new();
    if left != 0 {
        s.push_str(&display_name(env, left));
        s.push(' ');
    }
    s.push_str(&name.display());
    if right != 0 {
        s.push(' ');
        s.push_str(&display_name(env, right));
    }
    s
}

/// PG `validOperatorName`.
pub fn valid_operator_name(name: &str) -> bool {
    let len = name.len();
    if len == 0 || len >= 64 {
        return false;
    }
    if !name.chars().all(|c| "~!@#^&|`?+-*/%<>=".contains(c)) {
        return false;
    }
    if name.contains("/*") || name.contains("--") {
        return false;
    }
    let b = name.as_bytes();
    if len > 1 && (b[len - 1] == b'+' || b[len - 1] == b'-') && !name[..len - 1].chars().any(|c| "~!@#^&|`?%".contains(c)) {
        return false;
    }
    name != "!="
}

/// The two operand types of an operator reference.
fn oper_ref_types(env: &CatalogEnv, op: &OperRef) -> Result<(Oid, Oid)> {
    let l = match &op.left {
        Some(t) => resolve_tn(env, t)?,
        None => 0,
    };
    let r = match &op.right {
        Some(t) => resolve_tn(env, t)?,
        None => 0,
    };
    Ok((l, r))
}

/// PG `LookupOperWithArgs(oper, missing_ok)`: postfix forms are rejected (42601 `postfix operators
/// are not supported`), a missing operator is 42883 `operator does not exist: integer ### bigint`.
pub fn lookup_oper_with_args(env: &CatalogEnv, op: &OperRef, missing_ok: bool) -> Result<Option<Oid>> {
    let (l, r) = oper_ref_types(env, op)?;
    if r == 0 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "postfix operators are not supported"));
    }
    // A missing schema is no operator at all (42883 for both settings; IF EXISTS adds the schema NOTICE).
    let found = match env.lookup_operator(op.name.schema.as_deref(), &op.name.name, l, r) {
        Ok(f) => f,
        Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => None,
        Err(e) => return Err(e),
    };
    match found {
        Some(o) => Ok(Some(o)),
        None if missing_ok => Ok(None),
        None => Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("operator does not exist: {}", op_signature(env, &op.name, l, r)),
        )),
    }
}

struct OperatorRef<'a> {
    name: &'a str,
    ns: Oid,
    left: Oid,
    right: Oid,
}

/// Boolean operator attributes validated by [`validate_params`].
pub(super) struct OperatorFlags {
    pub commutator: bool,
    pub negator: bool,
    pub restrict: bool,
    pub join: bool,
    pub merges: bool,
    pub hashes: bool,
}

/// `OperatorValidateParams`.
pub(super) fn validate_params(left: Oid, right: Oid, result: Oid, flags: OperatorFlags) -> Result<()> {
    let e = |m: &str| Err(PgError::new(INVALID_FUNCTION_DEFINITION, m));
    if !(left != 0 && right != 0) {
        if flags.commutator {
            return e("only binary operators can have commutators");
        }
        if flags.join {
            return e("only binary operators can have join selectivity");
        }
        if flags.merges {
            return e("only binary operators can merge join");
        }
        if flags.hashes {
            return e("only binary operators can hash");
        }
    }
    if result != oids::BOOL {
        if flags.negator {
            return e("only boolean operators can have negators");
        }
        if flags.restrict {
            return e("only boolean operators can have restriction selectivity");
        }
        if flags.join {
            return e("only boolean operators can have join selectivity");
        }
        if flags.merges {
            return e("only boolean operators can merge join");
        }
        if flags.hashes {
            return e("only boolean operators can hash");
        }
    }
    Ok(())
}

impl<'a> CatalogTxn<'a> {
    /// `ValidateRestrictionEstimator`.
    fn restriction_estimator(&mut self, name: &QName) -> Result<Oid> {
        let env = self.env()?;
        let types = [oids::INTERNAL, oids::OID, oids::INTERNAL, oids::INT4];
        let f = lookup_func_exact(&env, name, &types, false)?.unwrap_or(0);
        if func_rettype(&env, f) != oids::FLOAT8 {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("restriction estimator function {} must return type float8", name.display()),
            ));
        }
        if f >= pgarbor_common::FIRST_NORMAL_OID && !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to specify a non-built-in restriction estimator function",
            ));
        }
        Ok(f)
    }

    /// `ValidateJoinEstimator`.
    fn join_estimator(&mut self, name: &QName) -> Result<Oid> {
        let env = self.env()?;
        let t5 = [oids::INTERNAL, oids::OID, oids::INTERNAL, oids::INT2, oids::INTERNAL];
        let f5 = lookup_func_exact(&env, name, &t5, true)?;
        let f4 = lookup_func_exact(&env, name, &t5[..4], true)?;
        let f = match (f5, f4) {
            (Some(_), Some(_)) => {
                return Err(PgError::new(
                    SqlState::AMBIGUOUS_FUNCTION,
                    format!("join estimator function {} has multiple matches", name.display()),
                ))
            }
            (Some(f), None) | (None, Some(f)) => f,
            (None, None) => lookup_func_exact(&env, name, &t5, false)?.unwrap_or(0),
        };
        if func_rettype(&env, f) != oids::FLOAT8 {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("join estimator function {} must return type float8", name.display()),
            ));
        }
        if f >= pgarbor_common::FIRST_NORMAL_OID && !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                "must be superuser to specify a non-built-in join estimator function",
            ));
        }
        Ok(f)
    }

    /// Ownership of an operator by the current user (`object_ownercheck`); 42501 `must be owner of
    /// operator <name>`.
    fn require_operator_owner(&mut self, oid: Oid, shown: &str) -> Result<()> {
        let addr = ObjectAddress::new(ObjClass::Operator, oid);
        match self.require_owner(&addr) {
            Ok(()) => Ok(()),
            Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => Err(errors::must_be_owner("operator", shown)),
            Err(e) => Err(e),
        }
    }

    /// CREATE OPERATOR (`DefineOperator` + `OperatorCreate`).
    pub fn create_operator(&mut self, name: &QName, defs: &[DefItem]) -> Result<Oid> {
        let env = self.env()?;
        let ns = env.object_creation_namespace_for(name.schema.as_deref(), &name.name)?;
        let cur = self.current_user();
        self.require_schema_create_for(cur, ns)?;

        let mut can_merge = false;
        let mut can_hash = false;
        let mut func: Option<QName> = None;
        let mut t1: Option<TypeName> = None;
        let mut t2: Option<TypeName> = None;
        let mut commutator: Option<QName> = None;
        let mut negator: Option<QName> = None;
        let mut restrict: Option<QName> = None;
        let mut join: Option<QName> = None;
        for d in defs {
            match d.name.as_str() {
                "leftarg" | "rightarg" => {
                    let (tn, setof) = def_typename(d)?;
                    if setof {
                        return Err(PgError::new(
                            INVALID_FUNCTION_DEFINITION,
                            "SETOF type not allowed for operator argument",
                        ));
                    }
                    if d.name == "leftarg" {
                        t1 = Some(tn);
                    } else {
                        t2 = Some(tn);
                    }
                }
                "function" | "procedure" => func = Some(def_qname(d)?),
                "commutator" => commutator = Some(def_qname(d)?),
                "negator" => negator = Some(def_qname(d)?),
                "restrict" => restrict = Some(def_qname(d)?),
                "join" => join = Some(def_qname(d)?),
                "hashes" => can_hash = def_bool(d)?,
                "merges" => can_merge = def_bool(d)?,
                "sort1" | "sort2" | "ltcmp" | "gtcmp" => can_merge = true,
                other => self.notice(
                    PgError::new(SqlState::SYNTAX_ERROR, format!("operator attribute \"{other}\" not recognized"))
                        .with_severity(Severity::Warning),
                ),
            }
        }
        let Some(func) = func else {
            return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "operator function must be specified"));
        };
        let left = match &t1 {
            Some(t) => resolve_tn(&env, t)?,
            None => 0,
        };
        let right = match &t2 {
            Some(t) => resolve_tn(&env, t)?,
            None => 0,
        };
        if left == 0 && right == 0 {
            return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "operator argument types must be specified"));
        }
        if right == 0 {
            return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "operator right argument type must be specified")
                .with_detail("Postfix operators are not supported."));
        }
        let fargs: Vec<Oid> = if left == 0 { vec![right] } else { vec![left, right] };
        for &t in &fargs {
            self.require_type_usage(t)?;
        }
        let proc = lookup_func_exact(&env, &func, &fargs, false)?.unwrap_or(0);
        self.require_function_execute(proc)?;
        self.require_type_usage(func_rettype(&env, proc))?;
        let restrict_oid = match &restrict {
            Some(r) => self.restriction_estimator(r)?,
            None => 0,
        };
        let join_oid = match &join {
            Some(j) => self.join_estimator(j)?,
            None => 0,
        };

        // OperatorCreate.
        if !crate::ddl::ext_operator::valid_operator_name(&name.name) {
            return Err(PgError::new(SqlState::INVALID_NAME, format!("\"{}\" is not a valid operator name", name.name)));
        }
        let env = self.env()?;
        let result = func_rettype(&env, proc);
        let existing = env.operator_in_namespace(ns, &name.name, left, right);
        let existing_info = existing.and_then(|o| env.operator_info(o));
        if let Some(info) = &existing_info {
            if info.proc != 0 {
                return Err(PgError::new(SqlState::DUPLICATE_FUNCTION, format!("operator {} already exists", name.name)));
            }
            // Exactly the role that made the shell may fill it in, a superuser included: the shell carries
            // that role's commutator and negator links (18.7 `OperatorCreate`).
            if self.snapshot()?.user_operator(info.oid).is_some_and(|o| o.owner != cur) {
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("must be owner of operator {}", name.name)));
            }
        }
        let shell = self.snapshot()?;
        let shell = existing.and_then(|o| shell.user_operator(o));
        let (old_commutator, old_negator) = shell.map_or((0, 0), |o| (o.commutator, o.negator));
        let oid = match &existing_info {
            Some(i) => i.oid,
            None => self.new_oid()?,
        };

        let base = OperatorRef { name: &name.name, ns, left, right };
        let mut self_commutator = false;
        let commutator_oid = match &commutator {
            Some(c) => {
                let o = self.other_operator(c, (right, left), &base)?;
                if o != 0 {
                    let shown = c.display();
                    self.require_operator_owner(o, &shown)?;
                } else {
                    self_commutator = true;
                }
                o
            }
            None => 0,
        };
        let negator_oid = match &negator {
            Some(n) => {
                let o = self.other_operator(n, (left, right), &base)?;
                if o != 0 {
                    let shown = n.display();
                    self.require_operator_owner(o, &shown)?;
                }
                if o == 0 || o == oid && existing_info.is_some() {
                    return Err(PgError::new(INVALID_FUNCTION_DEFINITION, "operator cannot be its own negator"));
                }
                o
            }
            None => 0,
        };
        // The links of a shell stay, or its partners would be left pointing at an operator that does not
        // point back.
        let mut commutator_oid = if self_commutator { oid } else { commutator_oid };
        let mut negator_oid = negator_oid;
        for (old, new, what) in [(old_commutator, &mut commutator_oid, "commutator"), (old_negator, &mut negator_oid, "negator")] {
            if old == 0 {
                continue;
            }
            if *new != 0 && *new != old {
                let other = self.env()?.operator_info(old).map_or_else(|| old.to_string(), |o| o.name);
                let message = format!("{what} operator {other} is already the {what} of operator {}", name.name);
                return Err(PgError::new(INVALID_FUNCTION_DEFINITION, message));
            }
            *new = old;
        }
        validate_params(
            left,
            right,
            result,
            OperatorFlags {
                commutator: commutator_oid != 0,
                negator: negator_oid != 0,
                restrict: restrict_oid != 0,
                join: join_oid != 0,
                merges: can_merge,
                hashes: can_hash,
            },
        )?;
        let op = Operator {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: cur,
            kind: if left != 0 { b'b' } else { b'l' },
            can_merge,
            can_hash,
            left,
            right,
            result,
            commutator: commutator_oid,
            negator: negator_oid,
            proc,
            restrict: restrict_oid,
            join: join_oid,
        };
        self.put_ext(ExtObject::Operator(op))?;
        if existing_info.is_none() {
            self.record_created(ObjectAddress::new(ObjClass::Operator, oid));
        }
        if commutator_oid != 0 || negator_oid != 0 {
            self.operator_upd(oid, commutator_oid, negator_oid)?;
        }
        Ok(oid)
    }

    /// `get_other_operator`: an existing operator, 0 for a self-link, or a new shell.
    fn other_operator(&mut self, other: &QName, other_types: (Oid, Oid), base: &OperatorRef<'_>) -> Result<Oid> {
        let (other_left, other_right) = other_types;
        let env = self.env()?;
        if let Some(o) = env.lookup_operator(other.schema.as_deref(), &other.name, other_left, other_right)? {
            return Ok(o);
        }
        let other_ns = env.object_creation_namespace_for(other.schema.as_deref(), &other.name)?;
        if other.name == base.name && other_ns == base.ns && other_left == base.left && other_right == base.right {
            return Ok(0);
        }
        let cur = self.current_user();
        self.require_schema_create_for(cur, other_ns)?;
        if !valid_operator_name(&other.name) {
            return Err(PgError::new(SqlState::INVALID_NAME, format!("\"{}\" is not a valid operator name", other.name)));
        }
        let oid = self.new_oid()?;
        let shell = Operator {
            oid,
            name: other.name.clone(),
            namespace: other_ns,
            owner: cur,
            kind: if other_left != 0 { b'b' } else { b'l' },
            can_merge: false,
            can_hash: false,
            left: other_left,
            right: other_right,
            result: 0,
            commutator: 0,
            negator: 0,
            proc: 0,
            restrict: 0,
            join: 0,
        };
        self.put_ext(ExtObject::Operator(shell))?;
        self.record_created(ObjectAddress::new(ObjClass::Operator, oid));
        Ok(oid)
    }

    /// `OperatorUpd(base, comm, neg, false)`: point the partners back at `base`.
    fn operator_upd(&mut self, base: Oid, comm: Oid, neg: Oid) -> Result<()> {
        for (other, is_comm) in [(comm, true), (neg, false)] {
            if other == 0 {
                continue;
            }
            let Some(info) = self.env()?.operator_info(other) else { continue };
            let current = if is_comm { info.commutator } else { info.negator };
            let refreshed = self.snapshot()?.user_operator(other).cloned();
            let current = refreshed.as_ref().map(|o| if is_comm { o.commutator } else { o.negator }).unwrap_or(current);
            if current != 0 && current != base {
                let third = self.env()?.operator_info(current).map(|o| o.name).unwrap_or_else(|| current.to_string());
                let (what, which) = if is_comm { ("commutator", "commutator") } else { ("negator", "negator") };
                return Err(PgError::new(
                    INVALID_FUNCTION_DEFINITION,
                    format!("{what} operator {} is already the {which} of operator {third}", info.name),
                ));
            }
            // The planner puts a partner in the operator's place, so both return one type. A shell has no
            // result yet and is checked when it is filled in (18.7 `UpdateOperatorLinks`).
            let result = refreshed.as_ref().map_or(info.result, |o| o.result);
            let base_operator = self.env()?.operator_info(base);
            let base_operator = base_operator.ok_or_else(|| errors::cache_lookup_failed("operator", base))?;
            if result != 0 && base_operator.result != 0 && result != base_operator.result {
                let what = if is_comm { "commutator" } else { "negator" };
                let message = format!(
                    "{what} operator {} does not return the same data type as operator {}",
                    info.name, base_operator.name
                );
                return Err(PgError::new(INVALID_FUNCTION_DEFINITION, message));
            }
            if current == base {
                continue;
            }
            match refreshed {
                Some(mut o) => {
                    if is_comm {
                        o.commutator = base;
                    } else {
                        o.negator = base;
                    }
                    self.put_ext(ExtObject::Operator(o))?;
                }
                None => {
                    self.require_operator_owner(other, &info.name)?;
                    let mut link = self
                        .snapshot()?
                        .builtin_operator_link(other)
                        .cloned()
                        .unwrap_or(BuiltinOperatorLink { oid: other, commutator: 0, negator: 0 });
                    if is_comm {
                        link.commutator = base;
                    } else {
                        link.negator = base;
                    }
                    self.put_ext(ExtObject::BuiltinOperatorLink(link))?;
                }
            }
        }
        Ok(())
    }
}

#[path = "ext_operator_alter.rs"]
mod alter;

/// Operator display for `OperInfo` users outside this file.
pub fn operator_name_of(info: &OperInfo) -> &str {
    &info.name
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use crate::vrel::pg_proc::PgOperator;
    use crate::vrel::{ScanContext, ScanRequest, VirtualRelation};
    use crate::NullSessionInfo;
    use pgarbor_types::catalog_data::{self, OprKind};
    use pgarbor_types::{Datum, IoConfig};

    fn tn(name: &str) -> TypeName {
        TypeName { schema: Some("pg_catalog".into()), name: name.into(), ..Default::default() }
    }

    fn def_op(name: &str, value: Option<DefVal>) -> DefItem {
        DefItem { name: name.into(), value, pos: None, arg_pos: None }
    }

    fn pg_op_links(env: &CatalogEnv, oid: Oid) -> (Oid, Oid) {
        let io = IoConfig::default();
        let ctx = ScanContext { env, session: &NullSessionInfo, io_config: &io };
        let req = ScanRequest { eq: vec![(0, Datum::Oid(oid))] };
        let rows = PgOperator.scan(&ctx, &req).expect("scan pg_operator");
        assert_eq!(rows.len(), 1);
        let schema = PgOperator.schema().expect("pg_operator schema");
        let com = schema.columns.iter().position(|c| c.name == "oprcom").unwrap();
        let neg = schema.columns.iter().position(|c| c.name == "oprnegate").unwrap();
        let to_oid = |d: &Datum| match d { Datum::Oid(o) => *o, other => panic!("expected oid, got {other:?}") };
        (to_oid(&rows[0][com]), to_oid(&rows[0][neg]))
    }

    fn builtin_op_defs(left: &str, right: &str, func: &str, link: (&str, &str)) -> Vec<DefItem> {
        vec![
            def_op("leftarg", Some(DefVal::Type { tn: tn(left), setof: false, qname: None })),
            def_op("rightarg", Some(DefVal::Type { tn: tn(right), setof: false, qname: None })),
            def_op("function", Some(DefVal::Oper(QName::new(Some("public".into()), func)))),
            def_op(link.0, Some(DefVal::Oper(QName::new(Some("pg_catalog".into()), link.1)))),
        ]
    }

    fn create_user_fn(kv: &mut pgarbor_common::MemKv, env: &CatalogEnv, name: &str, args: Vec<Oid>, ret: Oid) -> Result<CatalogEnv> {
        testing::run(kv, env, |t| {
            let oid = t.new_oid()?;
            let func = Function {
                oid, name: name.into(), namespace: 2200, owner: 10, language: crate::builtin::LANG_SQL,
                kind: FuncKind::Function, security_definer: false, leakproof: false, strict: false,
                retset: false, volatility: FuncVolatility::Immutable, parallel: b's', cost: 100.0,
                rows: 0.0, support: 0, ret,
                args: args.into_iter().map(|t| FuncArg { name: String::new(), type_oid: t, mode: ArgMode::In, default: None }).collect(),
                body: "SELECT true".into(), sql_body: None, config: Vec::new(), acl: None,
                depends_on: Vec::new(), extensions: Vec::new(), probin: None,
            };
            t.put(CatalogObject::Function(func))
        }).map(|(_, e)| e)
    }

    #[test]
    fn builtin_operator_link_roundtrip_conflict_and_acl() -> Result<()> {
        let target = catalog_data::OPERATORS
            .iter()
            .find(|o| o.kind == OprKind::Infix && o.result == oids::BOOL && o.commutator == 0 && o.negator == 0)
            .expect("pg18.7 has a binary bool builtin operator with oprcom=0 and oprnegate=0");
        let ltype = catalog_data::builtin_type(target.left).expect("left type").name;
        let rtype = catalog_data::builtin_type(target.right).expect("right type").name;

        let (mut kv, mut env) = testing::bootstrapped()?;
        env = create_user_fn(&mut kv, &env, "bop_comm_fn", vec![target.right, target.left], oids::BOOL)?;
        env = create_user_fn(&mut kv, &env, "bop_neg_fn", vec![target.left, target.right], oids::BOOL)?;
        env = create_user_fn(&mut kv, &env, "bop_badret_fn", vec![target.right, target.left], oids::INT4)?;

        // Non-superuser cannot link into a built-in operator (42501).
        let mut role_oid = 0;
        env = testing::run(&mut kv, &env, |t| {
            role_oid = t.new_oid()?;
            t.put(CatalogObject::Role(Role {
                oid: role_oid, name: "bop_user".into(), superuser: false, inherit: true,
                create_role: false, create_db: false, can_login: true, replication: false,
                bypass_rls: false, conn_limit: -1, password: None, valid_until: None,
                config: Vec::new(), superuser_config: Vec::new(),
            }))?;
            let mut pub_ns = t.snapshot()?.namespace(2200).unwrap().clone();
            pub_ns.acl = Some(vec![AclItem { grantee: 0, grantor: 10, privileges: acl_mode::USAGE | acl_mode::CREATE, grant_options: 0 }]);
            t.put(CatalogObject::Namespace(pub_ns))
        })?.1;
        let non_su = env.with_current_user(role_oid, &crate::search_path::SearchPath::default())?;
        let defs = builtin_op_defs(rtype, ltype, "bop_comm_fn", ("commutator", target.name));
        let err = testing::run(&mut kv, &non_su, |t| t.create_operator(&QName::new(Some("public".into()), "~~+"), &defs).map(|_| ())).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        assert!(err.message.contains("must be owner of operator"), "unexpected: {}", err.message);

        // Return-type mismatch is rejected with 42P13.
        let bad_defs = builtin_op_defs(rtype, ltype, "bop_badret_fn", ("commutator", target.name));
        let err = testing::run(&mut kv, &env, |t| t.create_operator(&QName::new(Some("public".into()), "~~?"), &bad_defs).map(|_| ())).unwrap_err();
        assert_eq!(err.sqlstate, INVALID_FUNCTION_DEFINITION);
        assert!(err.message.contains("does not return the same data type"), "unexpected: {}", err.message);

        // Link commutator and negator simultaneously onto the same built-in operator.
        let mut op_c = 0;
        let mut op_n = 0;
        let comm_defs = builtin_op_defs(rtype, ltype, "bop_comm_fn", ("commutator", target.name));
        env = testing::run(&mut kv, &env, |t| {
            op_c = t.create_operator(&QName::new(Some("public".into()), "~~+"), &comm_defs)?;
            Ok(())
        })?.1;
        assert_eq!(env.operator_info(target.oid).unwrap().commutator, op_c);
        assert_eq!(env.operator_info(target.oid).unwrap().negator, 0);
        assert_eq!(pg_op_links(&env, target.oid), (op_c, 0));

        let neg_defs = builtin_op_defs(ltype, rtype, "bop_neg_fn", ("negator", target.name));
        env = testing::run(&mut kv, &env, |t| {
            op_n = t.create_operator(&QName::new(Some("public".into()), "~~!"), &neg_defs)?;
            Ok(())
        })?.1;
        let info = env.operator_info(target.oid).unwrap();
        assert_eq!((info.commutator, info.negator), (op_c, op_n));
        assert_eq!(pg_op_links(&env, target.oid), (op_c, op_n));
        let cands = env.operator_candidates(Some("pg_catalog"), target.name)?;
        let cand = cands.iter().find(|c| c.oid == target.oid).unwrap();
        assert_eq!((cand.commutator, cand.negator), (op_c, op_n));

        // Second conflicting link is rejected with 42P13 (sees existing BuiltinOperatorLink).
        let err = testing::run(&mut kv, &env, |t| t.create_operator(&QName::new(Some("public".into()), "~~="), &comm_defs).map(|_| ())).unwrap_err();
        assert_eq!(err.sqlstate, INVALID_FUNCTION_DEFINITION);
        assert!(err.message.contains("is already the commutator of operator"), "unexpected: {}", err.message);

        // DROP first operator clears only commutator; DROP second removes the Ext entry completely.
        env = testing::run(&mut kv, &env, |t| t.drop_ext_object(ObjectAddress::new(ObjClass::Operator, op_c)).map(|_| ()))?.1;
        assert_eq!(pg_op_links(&env, target.oid), (0, op_n));
        assert!(env.snapshot().builtin_operator_link(target.oid).is_some());
        env = testing::run(&mut kv, &env, |t| t.drop_ext_object(ObjectAddress::new(ObjClass::Operator, op_n)).map(|_| ()))?.1;
        assert_eq!(pg_op_links(&env, target.oid), (0, 0));
        assert!(env.snapshot().builtin_operator_link(target.oid).is_none());
        assert_eq!(env.operator_info(target.oid).unwrap().commutator, 0);
        assert_eq!(env.operator_info(target.oid).unwrap().negator, 0);
        Ok(())
    }
}
