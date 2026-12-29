//! CREATE [OR REPLACE] FUNCTION / PROCEDURE and ALTER FUNCTION (catalog side). Lease CAT-19. PG
//! sources: `commands/functioncmds.c` (`CreateFunction`, `interpret_function_parameter_list`,
//! `compute_function_attributes`, `AlterFunction`), `catalog/pg_proc.c` (`ProcedureCreate`),
//! `catalog/namespace.c` (`FuncnameGetCandidates`), `parser/parse_func.c`
//! (`LookupFuncWithArgs`, `LookupFuncName`).
//!
//! The catalog stores the definition ([`Function`]); EXECUTING SQL / PL/pgSQL bodies is
//! pgarbor-exec's business (and later work). The binder resolves parameter types, defaults
//! (`FuncArg::default` as `StoredExpr`), the language and the body text; it validates SQL-language
//! bodies by analysis before calling `create_function` (PG `check_function_bodies`).
//!
//! ## `create_function(f, or_replace)` - `f.oid` is ignored (0)
//! Checks, oracle-verified (PG 18.6):
//! - `check_creatable_namespace`, `require_schema_create`; language must be SQL (14) or PL/pgSQL
//!   (13647) - `internal` (12) / `c` (13) -> 42501 `permission denied for language c` for
//!   non-superusers and 0A000 for superusers (no loadable code in PGArbor).
//! - parameters: IN/OUT/INOUT/VARIADIC/TABLE. Duplicate names among parameters of compatible
//!   modes -> 42P13 `parameter name "a" used more than once`; VARIADIC must be the last IN
//!   parameter (42P13 `VARIADIC parameter must be the last input parameter`) and an array type
//!   (42P13 `VARIADIC parameter must be an array`); a parameter with a default followed by one
//!   without -> 42P13 `input parameters after one with a default value must also have defaults`;
//!   OUT parameters cannot have defaults (42P13 `only input parameters can have default values`).
//! - return type derivation (`ProcedureCreate`): no OUT/TABLE params -> `f.ret` as given; exactly one
//!   OUT/INOUT param -> its type (a single TABLE column too, PG `TableFuncTypeName`); two or more
//!   -> `record` (2249); any TABLE column implies `retset`; procedures -> `ret = 2278` (void) unless INOUT params make it `record`. `f.ret`
//!   given with OUT params must match (42P13 `function result type must be integer because of OUT
//!   parameters`).
//! - identity: (namespace, name, IN-argument types incl. INOUT/VARIADIC) - an existing function
//!   with the same identity -> 42723 `errors::function_already_exists(name)` (oracle text:
//!   `function "f" already exists with same argument types`; same for procedure/function clashes
//!   because they share the name space) unless `or_replace`.
//! - **OR REPLACE** keeps OID, owner, ACL, comment, dependents; requires ownership
//!   (`must be owner of function f`); rejects: kind change (42809 `"p" is a procedure` DETAIL
//!   `Use DROP PROCEDURE...`: `cannot change routine kind` 42809 + DETAIL `"p" is a procedure.`),
//!   return type change (42P13 `errors::cannot_change_return_type(signature, detail)`; detail
//!   `Row type defined by OUT parameters is different.` for OUT changes), input parameter
//!   rename (42P13 `errors::cannot_change_param_name(param, signature)`), OUT parameter rename
//!   (`cannot change name of OUT parameter`... same family), removing defaults (42P13 `cannot remove
//!   parameter defaults from existing function` HINT `Use DROP FUNCTION f(integer) first.`),
//!   changing default values' types (42P13 `cannot change data type of existing parameter default value`).
//!   Everything else (volatility, strictness, body, cost, config, security) is replaced.
//! - Stores `Function` with `cost` default 100 (sql/plpgsql), `rows` 1000 for SRFs else 0,
//!   `parallel` 'u', `depends_on` for BEGIN ATOMIC bodies. Dependencies on argument/return/default
//!   types are derived by `depend.rs`.
//!
//! ## ALTER FUNCTION
//! `alter_function_attrs`: volatility, strictness, SECURITY DEFINER/INVOKER, LEAKPROOF, PARALLEL,
//! COST, ROWS (22023 `ROWS is not applicable when function does not return a set`), SET/RESET
//! config (`Function::config`). `rename_function`: new identity must be free (42723
//! `function g(integer) already exists in schema "zz_cat"` - oracle wording for rename clash:
//! `function ff(integer) already exists in schema "zz_cat"`). `set_function_schema`, `alter_function_owner`
//! (+ ACL rewrite). All need ownership.
//!
//! ## Signature formatting
//! [`format_signature`] renders `name(argtype,argtype)` exactly like PG `format_procedure` /
//! `pg_get_function_identity_arguments` + name: types via `pgarbor_types::names::format_type`,
//! separated by `,` WITHOUT space (`g(integer,integer[])`), qualified with the schema only when the
//! function is not visible in the search path (`qualified = true` forces it).
use super::spec::{ExprRewriter, NameChange};
use crate::acl::RoleGraph;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::display_name;
use pgarbor_types::oids;
use pgarbor_types::text::format::quote_identifier;

/// Builtin language OIDs (`pg_language`).
const LANG_INTERNAL: Oid = 12;
const LANG_C: Oid = 13;

/// New attribute values for ALTER FUNCTION (`None` = unchanged).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FunctionChanges {
    pub volatility: Option<FuncVolatility>,
    pub strict: Option<bool>,
    pub security_definer: Option<bool>,
    pub leakproof: Option<bool>,
    pub parallel: Option<u8>,
    pub cost: Option<f32>,
    pub rows: Option<f32>,
    pub support: Option<Oid>,
    /// `SET name = value` entries (`name=value`) to add/replace.
    pub set_config: Vec<String>,
    /// `RESET name` names to remove (`RESET ALL` = every entry: pass `reset_all`).
    pub reset_config: Vec<String>,
    pub reset_all: bool,
}

/// `name(argtype,argtype)` (module docs).
// CONTRACT
pub fn format_signature(env: &CatalogEnv, namespace: Oid, name: &str, arg_types: &[Oid], qualified: bool) -> Result<String> {
    let mut s = String::with_capacity(name.len() + 2 + arg_types.len() * 8);
    if qualified || !function_visible(env, namespace, name, arg_types)? {
        let snap = env.snapshot();
        let ns = snap.namespace(namespace).ok_or_else(|| errors::cache_lookup_failed("schema", namespace))?;
        s.push_str(&quote_identifier(&ns.name)?);
        s.push('.');
    }
    s.push_str(&quote_identifier(name)?);
    s.push('(');
    for (i, t) in arg_types.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&display_name(env, *t));
    }
    s.push(')');
    Ok(s)
}

/// PG `FunctionIsVisible` for a (name, IN-argument types) pair in `namespace`: a persisted match is
/// asked through `CatalogEnv::function_is_visible`; a not-yet-persisted signature follows the same
/// rule (the first matching schema on the search path wins).
fn function_visible(env: &CatalogEnv, namespace: Oid, name: &str, arg_types: &[Oid]) -> Result<bool> {
    let snap = env.snapshot();
    let found = snap
        .functions_in_namespace(namespace, name)
        .into_iter()
        .find(|f| f.in_arg_types().as_slice() == arg_types)
        .map(|f| f.oid);
    if let Some(oid) = found {
        return env.function_is_visible(oid);
    }
    for &schema in env.search_path() {
        if schema == namespace {
            return Ok(true);
        }
        if snap.functions_in_namespace(schema, name).into_iter().any(|f| f.in_arg_types().as_slice() == arg_types) {
            return Ok(false);
        }
    }
    Ok(false)
}

/// PG `funcname_signature_string`: unquoted name, types joined by `, `, no schema (used by the
/// "already exists in schema" messages).
pub(super) fn funcname_signature(env: &CatalogEnv, name: &str, arg_types: &[Oid]) -> Result<String> {
    let mut s = String::with_capacity(name.len() + 2 + arg_types.len() * 8);
    s.push_str(name);
    s.push('(');
    for (i, t) in arg_types.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push_str(&pgarbor_types::names::display_name(env, *t));
    }
    s.push(')');
    Ok(s)
}

fn invalid_definition(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState(*b"42P13"), msg)
}

/// Input-capable modes (PG `isinput`): IN, INOUT, VARIADIC.
fn is_input_mode(m: ArgMode) -> bool {
    matches!(m, ArgMode::In | ArgMode::InOut | ArgMode::Variadic)
}

/// Output-capable modes (PG: not IN and not VARIADIC): OUT, INOUT, TABLE.
fn is_output_mode(m: ArgMode) -> bool {
    matches!(m, ArgMode::Out | ArgMode::InOut | ArgMode::Table)
}

/// `DROP FUNCTION` / `DROP PROCEDURE` / `DROP AGGREGATE` hint word for a routine.
fn drop_command(f: &Function) -> &'static str {
    match f.kind {
        FuncKind::Procedure => "DROP PROCEDURE",
        FuncKind::Aggregate => "DROP AGGREGATE",
        FuncKind::Function | FuncKind::Window => "DROP FUNCTION",
    }
}

/// The result row layout implied by the output parameters (name, type) in declaration order.
pub fn output_row(args: &[FuncArg]) -> Vec<(String, Oid)> {
    args.iter()
        .filter(|a| is_output_mode(a.mode))
        .enumerate()
        .map(|(i, a)| {
            // PG `build_function_result_tupdesc_d`: an unnamed output is `columnN`.
            let name = if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() };
            (name, a.type_oid)
        })
        .collect()
}

/// `name` part of a stored `name=value` configuration entry.
fn config_name(entry: &str) -> &str {
    entry.split_once('=').map_or(entry, |(k, _)| k)
}

/// 42723 `function f(integer) already exists in schema "s"` for a rename / SET SCHEMA clash.
fn schema_clash_error(env: &CatalogEnv, snap: &CatalogSnapshot, namespace: Oid, name: &str, in_types: &[Oid]) -> Result<PgError> {
    let sig = funcname_signature(env, name, in_types)?;
    let schema = snap.namespace(namespace).map(|n| n.name.clone()).ok_or_else(|| errors::cache_lookup_failed("schema", namespace))?;
    Ok(PgError::new(SqlState::DUPLICATE_FUNCTION, format!("function {sig} already exists in schema \"{schema}\"")))
}

/// PG `interpret_function_parameter_list` checks, in PG's per-parameter order. Returns the required
/// result type when there are output parameters (`None` otherwise): the first output type for one
/// output parameter, `record` for two or more, and `record` for any output parameter of a procedure.
fn check_parameters(env: &CatalogEnv, is_procedure: bool, args: &[FuncArg]) -> Result<Option<Oid>> {
    let mut var_count = 0usize;
    let mut out_count = 0usize;
    let mut first_out: Oid = 0;
    let mut have_defaults = false;
    for (i, a) in args.iter().enumerate() {
        let is_input = is_input_mode(a.mode);
        if is_input && var_count > 0 {
            return Err(invalid_definition("VARIADIC parameter must be the last input parameter"));
        }
        if is_output_mode(a.mode) {
            if is_procedure {
                if var_count > 0 {
                    return Err(invalid_definition("VARIADIC parameter must be the last parameter"));
                }
                first_out = oids::RECORD;
            } else if out_count == 0 {
                first_out = a.type_oid;
            }
            out_count += 1;
        }
        if a.mode == ArgMode::Variadic {
            var_count += 1;
            let polymorphic = matches!(a.type_oid, oids::ANY | oids::ANYARRAY | oids::ANYCOMPATIBLEARRAY);
            let is_array = env.type_info(a.type_oid).is_some_and(|t| t.elem != 0);
            if !polymorphic && !is_array {
                return Err(invalid_definition("VARIADIC parameter must be an array"));
            }
        }
        if !a.name.is_empty() {
            for prev in &args[..i] {
                if prev.name.is_empty() {
                    continue;
                }
                // Pure IN does not conflict with pure OUT / TABLE, in either order.
                let cur_pure_in = matches!(a.mode, ArgMode::In | ArgMode::Variadic);
                let cur_pure_out = matches!(a.mode, ArgMode::Out | ArgMode::Table);
                let prev_pure_in = matches!(prev.mode, ArgMode::In | ArgMode::Variadic);
                let prev_pure_out = matches!(prev.mode, ArgMode::Out | ArgMode::Table);
                if (cur_pure_in && prev_pure_out) || (prev_pure_in && cur_pure_out) {
                    continue;
                }
                if prev.name == a.name {
                    return Err(invalid_definition(format!("parameter name \"{}\" used more than once", a.name)));
                }
            }
        }
        if a.default.is_some() {
            if !is_input {
                return Err(invalid_definition("only input parameters can have default values"));
            }
            have_defaults = true;
        } else {
            if is_input && have_defaults {
                return Err(invalid_definition("input parameters after one with a default value must also have defaults"));
            }
            if is_procedure && have_defaults {
                return Err(invalid_definition("procedure OUT parameters cannot appear after one with a default value"));
            }
        }
    }
    Ok(match out_count {
        0 => None,
        1 => Some(first_out),
        _ => Some(oids::RECORD),
    })
}

/// Rewrites one stored expression when it depends on `target`; returns whether it changed.
fn rewrite_if_depends(
    expr: &mut StoredExpr,
    target: ObjectAddress,
    change: &NameChange,
    rewriter: &dyn ExprRewriter,
    env: &CatalogEnv,
) -> Result<bool> {
    if !expr.depends_on.contains(&target) {
        return Ok(false);
    }
    let rewritten = rewriter.rewrite(expr, change, env)?;
    *expr = rewritten;
    Ok(true)
}

impl<'a> CatalogTxn<'a> {
    /// CREATE [OR REPLACE] FUNCTION/PROCEDURE (module docs). Returns the function OID.
    // CONTRACT
    pub fn create_function(&mut self, f: &Function, or_replace: bool) -> Result<Oid> {
        self.check_creatable_object_namespace(f.namespace, &f.name)?;
        self.require_schema_create(f.namespace)?;
        let cur_user = self.current_user();
        match f.language {
            LANG_INTERNAL => {
                if !self.is_superuser(cur_user)? {
                    return Err(errors::permission_denied_for("language", "internal"));
                }
            }
            LANG_C => {
                if !self.is_superuser(cur_user)? {
                    return Err(errors::permission_denied_for("language", "c"));
                }
                // The executor looks `probin` up in the native libraries once the function is in the catalog.
                if f.probin.is_none() {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "language \"c\" functions cannot be loaded: PGArbor has no loadable code",
                    ));
                }
            }
            // Trusted languages need USAGE, untrusted ones superuser.
            other => {
                let Some(lang) = self.snapshot()?.language(other) else {
                    return Err(PgError::internal(format!("cache lookup failed for language {other}")));
                };
                if lang.trusted {
                    self.require_language_usage(cur_user, &lang)?;
                } else if !self.is_superuser(cur_user)? {
                    return Err(errors::permission_denied_for("language", &lang.name));
                }
            }
        }
        for a in &f.args {
            self.require_type_usage(a.type_oid)?;
        }
        self.require_type_usage(f.ret)?;
        self.store_function(f, or_replace)
    }

    /// Check and store a routine whose language the user may use (PG `ProcedureCreate`). The owner is
    /// the current user.
    pub(super) fn store_function(&mut self, f: &Function, or_replace: bool) -> Result<Oid> {
        let owner = self.current_user();
        self.store_function_owned(f, or_replace, owner)
    }

    /// [`Self::store_function`] for a routine another role owns: PG `makeRangeConstructors` and
    /// `makeMultirangeConstructors` pass BOOTSTRAP_SUPERUSERID as the owner.
    pub(super) fn store_function_owned(&mut self, f: &Function, or_replace: bool, owner: Oid) -> Result<Oid> {
        let cur_user = owner;
        let env = self.env()?;
        let proc_kind = f.kind == FuncKind::Procedure;
        let required = check_parameters(&env, proc_kind, &f.args)?;
        let has_table = f.args.iter().any(|a| a.mode == ArgMode::Table);
        let (ret, retset) = if proc_kind {
            (required.unwrap_or(oids::VOID), false)
        } else {
            let ret = match required {
                Some(req) => {
                    if f.ret == 0 || f.ret == req {
                        req
                    } else {
                        return Err(invalid_definition(format!(
                            "function result type must be {} because of OUT parameters",
                            pgarbor_types::names::display_name(&env, req)
                        )));
                    }
                }
                None => {
                    if f.ret == 0 {
                        return Err(invalid_definition("function result type must be specified"));
                    }
                    f.ret
                }
            };
            (ret, f.retset || has_table)
        };

        let cost = if f.cost == 0.0 {
            if matches!(f.language, LANG_INTERNAL | LANG_C) { 1.0 } else { 100.0 }
        } else if f.cost > 0.0 {
            f.cost
        } else {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "COST must be positive"));
        };
        let rows_given = f.rows != 0.0;
        if rows_given && (f.rows.is_nan() || f.rows <= 0.0) {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "ROWS must be positive"));
        }
        if rows_given && !retset {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "ROWS is not applicable when function does not return a set",
            ));
        }
        let rows = if !retset {
            0.0
        } else if rows_given {
            f.rows
        } else {
            1000.0
        };
        let parallel = match f.parallel {
            0 => b'u',
            p @ (b's' | b'r' | b'u') => p,
            p => return Err(PgError::internal(format!("invalid parallel safety value {p}"))),
        };

        let mut func = f.clone();
        func.ret = ret;
        func.retset = retset;
        func.cost = cost;
        func.rows = rows;
        func.parallel = parallel;

        let in_types = func.in_arg_types();
        let existing: Option<Function> = self
            .snapshot()?
            .functions_in_namespace(func.namespace, &func.name)
            .into_iter()
            .find(|g| g.in_arg_types() == in_types)
            .cloned();

        let oid = match existing {
            Some(old) => {
                if !or_replace {
                    return Err(errors::function_already_exists(&func.name));
                }
                self.require_owner(&ObjectAddress::proc(old.oid))?;
                if old.kind != func.kind {
                    let detail = match old.kind {
                        FuncKind::Aggregate => "is an aggregate function.",
                        FuncKind::Function => "is a function.",
                        FuncKind::Procedure => "is a procedure.",
                        FuncKind::Window => "is a window function.",
                    };
                    return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot change routine kind")
                        .with_detail(format!("\"{}\" {detail}", func.name)));
                }
                let sig = self.routine_signature(&old)?;
                let hint_err = |msg: &str, detail: Option<&str>| -> PgError {
                    let mut e = invalid_definition(msg).with_hint(format!("Use {} {sig} first.", drop_command(&old)));
                    if let Some(d) = detail {
                        e = e.with_detail(d);
                    }
                    e
                };
                if func.ret != old.ret || func.retset != old.retset {
                    if proc_kind {
                        return Err(hint_err("cannot change whether a procedure has output parameters", None));
                    }
                    return Err(errors::cannot_change_return_type(&sig, None));
                }
                if func.ret == oids::RECORD && output_row(&old.args) != output_row(&func.args) {
                    if proc_kind {
                        return Err(hint_err(
                            "cannot change return type of existing function",
                            Some("Row type defined by OUT parameters is different."),
                        ));
                    }
                    return Err(errors::cannot_change_return_type(
                        &sig,
                        Some("Row type defined by OUT parameters is different."),
                    ));
                }
                let old_in: Vec<&FuncArg> = old.args.iter().filter(|a| is_input_mode(a.mode)).collect();
                let new_in: Vec<&FuncArg> = func.args.iter().filter(|a| is_input_mode(a.mode)).collect();
                for (j, oa) in old_in.iter().enumerate() {
                    if oa.name.is_empty() {
                        continue;
                    }
                    let same = new_in.get(j).is_some_and(|na| na.name == oa.name);
                    if !same {
                        if proc_kind {
                            let msg = format!("cannot change name of input parameter \"{}\"", oa.name);
                            return Err(hint_err(&msg, None));
                        }
                        return Err(errors::cannot_change_param_name(&oa.name, &sig));
                    }
                }
                let old_defaults = old.n_defaults() as usize;
                if old_defaults > 0 {
                    let new_defaults = func.n_defaults() as usize;
                    if new_defaults < old_defaults {
                        return Err(hint_err("cannot remove parameter defaults from existing function", None));
                    }
                    // Defaults always cover the last input parameters; compare the types of the
                    // defaulted parameters pairwise (PG compares the coerced default expressions).
                    let old_base = old_in.len().saturating_sub(old_defaults);
                    let new_base = new_in.len().saturating_sub(old_defaults);
                    for k in 0..old_defaults {
                        if let (Some(o), Some(n)) = (old_in.get(old_base + k), new_in.get(new_base + k))
                            && o.type_oid != n.type_oid {
                                return Err(hint_err("cannot change data type of existing parameter default value", None));
                            }
                    }
                }
                // OID, owner and ACL are kept; everything else is replaced.
                let mut stored = func.clone();
                stored.oid = old.oid;
                stored.owner = old.owner;
                stored.acl = old.acl.clone();
                let oid = old.oid;
                self.put(CatalogObject::Function(stored))?;
                oid
            }
            None => {
                let oid = self.new_oid()?;
                func.oid = oid;
                func.owner = cur_user;
                func.acl = None;
                self.put(CatalogObject::Function(func))?;
                self.record_created(ObjectAddress::proc(oid));
                oid
            }
        };
        // PG `fmgr_internal_validator`: it runs after the row checks and ignores
        // `check_function_bodies`. An error aborts the statement, so the row above is discarded.
        if f.language == LANG_INTERNAL && pgarbor_types::catalog_data::procs_with_prosrc(&f.body).next().is_none() {
            return Err(PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                format!("there is no built-in function named \"{}\"", f.body),
            ));
        }
        Ok(oid)
    }
}

#[path = "function_alter.rs"]
mod alter;

#[cfg(test)]
#[path = "function_tests.rs"]
mod tests;
