//! Variables in SQL text (PG `plpgsql_pre/post_column_ref` + `plpgsql_param_ref`) and the evaluation
//! of expressions and statements through [`crate::spi`] with PG's error decoration
//! (`_SPI_error_callback`, `exec_eval_expr`).
use pgarbor_types::TypeEnv;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use pgarbor_catalog::env::BindingContext;
use pgarbor_catalog::invalidation::PlanDeps;
use pgarbor_catalog::model::ObjClass;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, ResolvedSearchPath};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::plhook::{PlConflict, PlVarHook};
use pgarbor_sql::deparse::query::statement_dependencies;
use pgarbor_sql::ir::{BoundExpr, BoundStatement, DistinctSpec, QueryBody, TransitionTable};
use pgarbor_sql::plpgsql::PlSql;
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::{Datum, TypeId};

use super::state::{field_of, resolve_parts, Scope, Var, VarRef};
use crate::context::ExecContext;
use crate::spi;
use crate::triggers::TransitionTables;

thread_local! {
    static PARSE_CACHE: RefCell<HashMap<String, Rc<[RawStatement]>>> = RefCell::new(HashMap::new());
}

/// Parse SQL text with a small per-thread cache (parsing is pure under standard strings; with
/// `standard_conforming_strings` off the text is lexed, and warns, each time).
pub fn parse_cached(cx: &ExecContext, text: &str) -> Result<Rc<[RawStatement]>> {
    if !spi::lexing(cx).standard_conforming_strings {
        return Ok(Rc::from(spi::parse_in_session(cx, text)?));
    }
    if let Some(p) = PARSE_CACHE.with(|c| c.borrow().get(text).cloned()) {
        return Ok(p);
    }
    let parsed: Rc<[RawStatement]> = Rc::from(spi::parse(text)?);
    PARSE_CACHE.with(|c| {
        let mut m = c.borrow_mut();
        if m.len() > 4096 {
            m.clear();
        }
        m.insert(text.to_string(), Rc::clone(&parsed));
    });
    Ok(parsed)
}

/// Binding environment attributes that must match to reuse a cached PL/pgSQL statement.
struct BoundEnvKey {
    path: ResolvedSearchPath,
    current_user: Oid,
    session_user: Oid,
    row_security: bool,
    replica_role: bool,
}

impl BoundEnvKey {
    fn of(env: &CatalogEnv) -> Self {
        Self {
            path: env.path().clone(),
            current_user: env.current_user(),
            session_user: env.session_user(),
            row_security: env.row_security(),
            replica_role: env.replica_role(),
        }
    }

    fn matches(&self, env: &CatalogEnv) -> bool {
        self.path == *env.path()
            && self.current_user == env.current_user()
            && self.session_user == env.session_user()
            && self.row_security == env.row_security()
            && self.replica_role == env.replica_role()
    }
}

/// Cached generic plan for a PL/pgSQL statement, keeping folded composite constants and their
/// stamps valid until a dependency recorded in `deps` changes (PG 18.7 `plancache.c`).
struct CachedPlPlan {
    plan: Rc<pgarbor_plan::Plan>,
    types: Vec<TypeId>,
    plan_role: Option<Oid>,
    snapshot: CatalogSnapshot,
    deps: PlanDeps,
}

/// A statement bound by an earlier execution and what that binding relied on.
pub struct KeptStatement {
    context: BindingContext,
    env_key: BoundEnvKey,
    snapshot: RefCell<CatalogSnapshot>,
    query_deps: PlanDeps,
    /// The `transform_null_equals` of the analysis.
    transform: bool,
    params: Vec<TypeId>,
    lookups: Vec<Lookup>,
    bound: Rc<BindOutput>,
    cached_plan: RefCell<Option<CachedPlPlan>>,
}

fn discard_caches(cx: &ExecContext) -> bool {
    cx.se
        .guc
        .get("debug_discard_caches")
        .and_then(|v| v.parse::<i64>().ok())
        .is_some_and(|n| n > 0)
}

fn merge_views(mut deps: PlanDeps, views: &[Oid]) -> PlanDeps {
    for &view in views {
        if !deps.relations.contains(&view) {
            deps.relations.push(view);
        }
    }
    deps
}

type ParsedLegacyMap = HashMap<(u64, usize, String), Rc<[RawStatement]>>;
type BoundEntry = (Rc<BindOutput>, Rc<VarHook>, Option<Rc<KeptStatement>>);

/// The bound statements of one function by their place in its body and text.
#[derive(Default)]
pub struct KeptStatements {
    bound: RefCell<HashMap<usize, HashMap<String, Rc<KeptStatement>>>>,
    /// Parsed under `standard_conforming_strings = off`, by body, place and text: PG's scanner warns when
    /// it first reads an expression, not at each execution.
    parsed: RefCell<ParsedLegacyMap>,
}

/// Session (backend pid), function, trigger (else 0) and input types.
type KeptKey = (i32, Oid, Oid, Vec<TypeId>, Oid);

thread_local! {
    static KEPT: RefCell<HashMap<KeptKey, Rc<KeptStatements>>> = RefCell::new(HashMap::new());
}

/// Drop every statement kept for session `pid` (its end, or DISCARD PLANS).
pub fn forget_statements(pid: i32) {
    // A session can end while the thread's locals are being torn down.
    let _ = KEPT.try_with(|k| k.borrow_mut().retain(|(p, ..), _| *p != pid));
}

/// Binder hook over the interpreter's variables (module docs).
pub struct VarHook {
    vars: Rc<RefCell<Vec<Var>>>,
    scopes: Rc<RefCell<Vec<Scope>>>,
    /// Number of `$n` parameters declared before the variable slots.
    base: u32,
    /// The variable slot of each `$n` parameter (`$n` is `param_slots[n - 1]`).
    param_slots: Vec<usize>,
    /// Values of the variable references made so far (slot `base + i + 1`).
    pub extra: RefCell<Vec<(TypeId, Datum)>>,
    /// The variable each entry of `extra` refers to and where the text names it (same order).
    refs: RefCell<Vec<(VarRef, Option<u32>)>>,
    /// The routine parameters the statement names (their slots); they keep their own `$n`.
    used_params: RefCell<Vec<usize>>,
    /// Every name the binder asked about and the type it got (`None` = not a variable).
    lookups: RefCell<Vec<Lookup>>,
    conflict: PlConflict,
    /// Collation of the function call, or 0.
    collation: Oid,
    tables: Rc<TransitionTables>,
}

struct Lookup {
    qualifier: Vec<String>,
    name: String,
    pos: Option<u32>,
    ty: Option<TypeId>,
}

impl VarHook {
    /// The distinct variables and record fields referenced by the statement bound last: variables in
    /// declaration order, then fields (by their field name alone, as PG names them) as written.
    pub fn referenced(&self) -> Vec<(String, TypeId, Datum)> {
        let vars = self.vars.borrow();
        let refs = self.refs.borrow();
        let extra = self.extra.borrow();
        let params: Vec<_> =
            self.used_params.borrow().iter().map(|&i| ((VarRef::Var(i), None), (vars[i].ty, vars[i].outer_value()))).collect();
        let mut found: Vec<_> = refs.iter().zip(extra.iter()).chain(params.iter().map(|(r, v)| (r, v))).collect();
        // The binder does not resolve references in text order.
        found.sort_by_key(|((r, pos), _)| match r {
            VarRef::Var(i) => (false, *i, None),
            VarRef::Field(..) => (true, 0, *pos),
        });
        let mut seen = HashSet::new();
        found
            .into_iter()
            .filter(|((r, _), _)| {
                seen.insert(match r {
                    VarRef::Var(i) => (*i, None),
                    VarRef::Field(i, f) => (*i, Some(f.as_str())),
                })
            })
            .map(|((r, _), (t, v))| {
                let name = match r {
                    VarRef::Var(i) => vars[*i].name.clone(),
                    VarRef::Field(_, f) => f.clone(),
                };
                (name, *t, v.clone())
            })
            .collect()
    }
}

impl VarHook {
    /// Look the names of an earlier bind up again, in the same order. True when each means what it
    /// meant then, which leaves this hook as a new bind would have.
    fn replay(&self, lookups: &[Lookup]) -> bool {
        lookups.iter().all(|l| match self.reference(&l.qualifier, &l.name, l.pos) {
            Ok(found) => found.map(|e| e.ty) == l.ty,
            Err(_) => false,
        })
    }

    fn reference(&self, qualifier: &[String], name: &str, pos: Option<u32>) -> Result<Option<BoundExpr>> {
        let mut parts: Vec<String> = qualifier.to_vec();
        parts.push(name.to_string());
        // `rec.*` is never a field named `*`: it is the whole row of `rec` (below).
        let r = {
            let scopes = self.scopes.borrow();
            let vars = self.vars.borrow();
            if name == "*" { None } else { resolve_parts(&scopes, &vars, &parts) }
        };
        let r = match r {
            Some(r) => r,
            // `rec.*`: the whole row of a composite variable (PG `plpgsql_post_column_ref` on a row or record).
            None if name == "*" && !qualifier.is_empty() => {
                let whole = {
                    let scopes = self.scopes.borrow();
                    let vars = self.vars.borrow();
                    resolve_parts(&scopes, &vars, qualifier)
                };
                match whole {
                    Some(VarRef::Var(i)) if self.vars.borrow()[i].is_record() || self.vars.borrow()[i].rec_fields.is_some() => {
                        VarRef::Var(i)
                    }
                    _ => return Ok(None),
                }
            }
            None => return Ok(None),
        };
        let (value, ty) = {
            let vars = self.vars.borrow();
            match &r {
                VarRef::Var(i) => {
                    let v = &vars[*i];
                    (v.outer_value(), v.ty)
                }
                // A field that kept its literal unknown (`r := row('a')`) is read as text.
                VarRef::Field(i, f) => match field_of(&vars[*i], f)? {
                    (value, ty) if ty.oid == pgarbor_types::oids::UNKNOWN => (value, TypeId::TEXT),
                    other => other,
                },
            }
        };
        // Every use of one variable in a statement is the same `$n` (PG `replace_nonsql_param` maps a datum
        // to one parameter), so `unique1/p1` and `unique1/$1` of the same datum match in GROUP BY.
        // A routine parameter is already `$n` (its slot is `param_slots[n-1]`), so the name is that `$n` too.
        if let VarRef::Var(i) = &r
            && let Some(j) = self.param_slots.iter().position(|&slot| slot == *i) {
                self.used_params.borrow_mut().push(*i);
                return Ok(Some(BoundExpr::param(j as u32 + 1, ty)));
            }
        let mut extra = self.extra.borrow_mut();
        let mut refs = self.refs.borrow_mut();
        if let Some(k) = refs.iter().position(|(seen, _)| *seen == r) {
            return Ok(Some(BoundExpr::param(self.base + k as u32 + 1, ty)));
        }
        extra.push((ty, value));
        refs.push((r.clone(), pos));
        let extra_len = u32::try_from(extra.len()).map_err(|_| {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "PL/pgSQL statement has too many variable references")
        })?;
        let param_no = self.base.checked_add(extra_len).ok_or_else(|| {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "PL/pgSQL statement has too many parameters")
        })?;
        Ok(Some(BoundExpr::param(param_no, ty)))
    }
}

impl PlVarHook for VarHook {
    fn transition_table(&self, name: &str) -> Option<TransitionTable> {
        self.tables.get(name)
    }
    fn resolve(&self, qualifier: &[String], name: &str, pos: Option<u32>) -> Result<Option<BoundExpr>> {
        let found = self.reference(qualifier, name, pos)?;
        let ty = found.as_ref().map(|e| e.ty);
        self.lookups.borrow_mut().push(Lookup { qualifier: qualifier.to_vec(), name: name.to_string(), pos, ty });
        Ok(found)
    }
    fn conflict(&self) -> PlConflict {
        self.conflict
    }
    fn call_collation(&self) -> Oid {
        self.collation
    }
    fn param_collation(&self, number: u32, env: &dyn TypeEnv) -> Option<Oid> {
        let slot = number.checked_sub(1)?;
        let variable = match self.param_slots.get(slot as usize) {
            Some(&i) => i,
            None => match self.refs.borrow().get((slot - self.base) as usize)? {
                (VarRef::Var(i), _) => *i,
                // A field of a variable of a composite type (a rowtype, NEW, OLD) has its column's collation.
                (VarRef::Field(i, field), _) => {
                    let vars = self.vars.borrow();
                    let fields = env.composite_fields(vars.get(*i)?.ty.oid)?;
                    return fields.iter().find(|f| !f.dropped && f.name == *field).map(|f| f.collation).filter(|c| *c != 0);
                }
            },
        };
        self.vars.borrow().get(variable).map(|v| v.collation).filter(|c| *c != 0)
    }
}

/// How an expression's errors are labeled.
#[derive(Clone, Copy)]
pub enum ExprKind<'a> {
    /// `PL/pgSQL expression "<text>"`.
    Expr,
    /// `PL/pgSQL assignment "<full>"`, with the expression starting `prefix_chars` into `full`.
    Assign { full: &'a PlSql },
}

/// The bound statement is a PG "simple expression" (no FROM, no clauses, no sub-queries): errors at
/// run time get no SPI context line.
fn is_simple(stmt: &BoundStatement) -> bool {
    let BoundStatement::Query(q) = stmt else { return false };
    if !q.ctes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() || !q.locking.is_empty() {
        return false;
    }
    let QueryBody::Select(s) = &q.body else { return false };
    s.from.is_empty()
        && s.where_.is_none()
        && s.having.is_none()
        && matches!(s.distinct, DistinctSpec::None)
        && !s.has_aggs
        && !s.has_windows
        && !s.has_target_srfs
        && !s.has_sublinks
        && s.group_by == Default::default()
}

/// What a catalog change must touch to have the statement analysed again.
fn plan_deps(cx: &ExecContext, bound: &BindOutput) -> Result<PlanDeps> {
    // The views are gone from the bound tree, so they are listed apart.
    let mut deps = PlanDeps { relations: bound.views.clone(), uses_search_path: true, ..PlanDeps::default() };
    for object in statement_dependencies(&cx.se.env, &bound.statement)? {
        match object.class {
            ObjClass::Relation => deps.relations.push(object.oid),
            ObjClass::Type => deps.types.push(object.oid),
            ObjClass::Proc => deps.functions.push(object.oid),
            _ => {}
        }
    }
    Ok(deps)
}

#[path = "hook_interp.rs"]
mod hook_interp;

fn not_read_only(command: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{command} is not allowed in a non-volatile function"))
}

/// Notices raised while lexing `SELECT <expr>` (the `escape_string_warning` ones) name `shown`, as PG
/// lexes the bare expression or assignment: its position is in that text, where the expression begins
/// after `before` characters.
fn rebase_expr_notices(cx: &ExecContext, from: usize, text: &str, shown: &str, before: i64) {
    const SELECT_CHARS: i64 = "SELECT ".len() as i64;
    let mut n = cx.se.notices.borrow_mut();
    for item in n.iter_mut().skip(from) {
        if item.internal_query.as_deref() == Some(text) {
            item.internal_query = Some(shown.to_string());
            item.internal_position = item.internal_position.map(|p| (i64::from(p) - SELECT_CHARS + before).max(1) as u32);
        }
    }
}

/// Append a CONTEXT line to the notices queued since index `from`.
pub fn annotate_notices(cx: &ExecContext, from: usize, line: &str) {
    let mut n = cx.se.notices.borrow_mut();
    let len = n.len();
    for item in n.iter_mut().take(len).skip(from) {
        let old = std::mem::replace(item, PgError::notice(""));
        *item = old.with_context_line(line.to_string());
    }
}

/// Binds dynamic SQL (EXECUTE), which sees the function's transition tables but not its variables.
struct DynamicHook(Rc<TransitionTables>, u32, RefCell<Option<String>>);

impl PlVarHook for DynamicHook {
    fn resolve(&self, _qualifier: &[String], _name: &str, _pos: Option<u32>) -> Result<Option<BoundExpr>> {
        Ok(None)
    }
    fn conflict(&self) -> PlConflict {
        PlConflict::UseColumn
    }
    fn transition_table(&self, name: &str) -> Option<TransitionTable> {
        let table = self.0.get(name)?;
        self.2.borrow_mut().get_or_insert_with(|| name.to_string());
        Some(table)
    }
    fn used_transition_table(&self) -> Option<String> {
        self.2.borrow().clone()
    }
    fn param_count(&self) -> Option<u32> {
        Some(self.1)
    }
}

/// Binds a statement that may not refer to any `$n`: each one is 42P02 at its position.
struct NoParams;

impl PlVarHook for NoParams {
    fn resolve(&self, _qualifier: &[String], _name: &str, _pos: Option<u32>) -> Result<Option<BoundExpr>> {
        Ok(None)
    }
    fn conflict(&self) -> PlConflict {
        PlConflict::Error
    }
    fn param_count(&self) -> Option<u32> {
        Some(0)
    }
}
