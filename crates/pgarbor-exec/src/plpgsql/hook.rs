//! Variables in SQL text (PG `plpgsql_pre/post_column_ref` + `plpgsql_param_ref`) and the evaluation
//! of expressions and statements through [`crate::spi`] with PG's error decoration
//! (`_SPI_error_callback`, `exec_eval_expr`).
use pgarbor_types::TypeEnv;
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use pgarbor_catalog::env::BindingContext;
use pgarbor_catalog::invalidation::{self, PlanDeps};
use pgarbor_catalog::model::ObjClass;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, ResolvedSearchPath};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::plhook::{PlConflict, PlVarHook};
use pgarbor_sql::deparse::query::statement_dependencies;
use pgarbor_sql::ir::{BoundExpr, BoundStatement, DistinctSpec, QueryBody, TransactionStmt, TransitionTable};
use pgarbor_sql::plpgsql::{PlSql, VarConflict};
use pgarbor_sql::{BindOutput, RawStatement};
use pgarbor_types::{oids, Datum, TypeId};

use super::state::{field_of, resolve_parts, ErrSite, Interp, Scope, Var, VarRef};
use crate::context::{ExecContext, PlAnalysis, PlSearchPath, PlStatementKey};
use crate::spi::{self, SpiResult};
use crate::triggers::TransitionTables;

thread_local! {
    static PARSE_CACHE: RefCell<HashMap<String, Rc<Vec<RawStatement>>>> = RefCell::new(HashMap::new());
}

/// Parse SQL text with a small per-thread cache (parsing is pure under standard strings; with
/// `standard_conforming_strings` off the text is lexed, and warns, each time).
pub fn parse_cached(cx: &ExecContext, text: &str) -> Result<Rc<Vec<RawStatement>>> {
    if !spi::lexing(cx).standard_conforming_strings {
        return Ok(Rc::new(spi::parse_in_session(cx, text)?));
    }
    if let Some(p) = PARSE_CACHE.with(|c| c.borrow().get(text).cloned()) {
        return Ok(p);
    }
    let parsed = Rc::new(spi::parse(text)?);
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

/// The bound statements of one function by their place in its body and text.
#[derive(Default)]
pub struct KeptStatements {
    bound: RefCell<HashMap<usize, HashMap<String, Rc<KeptStatement>>>>,
    /// Parsed under `standard_conforming_strings = off`, by body, place and text: PG's scanner warns when
    /// it first reads an expression, not at each execution.
    parsed: RefCell<HashMap<(u64, usize, String), Rc<Vec<RawStatement>>>>,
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
        if let VarRef::Var(i) = &r {
            if let Some(j) = self.param_slots.iter().position(|&slot| slot == *i) {
                self.used_params.borrow_mut().push(*i);
                return Ok(Some(BoundExpr::param(j as u32 + 1, ty)));
            }
        }
        let mut extra = self.extra.borrow_mut();
        let mut refs = self.refs.borrow_mut();
        if let Some(k) = refs.iter().position(|(seen, _)| *seen == r) {
            return Ok(Some(BoundExpr::param(self.base + k as u32 + 1, ty)));
        }
        extra.push((ty, value));
        refs.push((r.clone(), pos));
        Ok(Some(BoundExpr::param(self.base + extra.len() as u32, ty)))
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

impl Interp {
    pub fn make_hook(&self) -> Rc<VarHook> {
        let conflict = match self.conflict() {
            VarConflict::Error => PlConflict::Error,
            VarConflict::UseVariable => PlConflict::UseVariable,
            VarConflict::UseColumn => PlConflict::UseColumn,
        };
        Rc::new(VarHook {
            vars: Rc::clone(&self.vars),
            scopes: Rc::clone(&self.scopes),
            base: self.param_slots.len() as u32,
            param_slots: self.param_slots.clone(),
            extra: RefCell::new(Vec::new()),
            refs: RefCell::new(Vec::new()),
            used_params: RefCell::new(Vec::new()),
            lookups: RefCell::new(Vec::new()),
            conflict,
            collation: self.collation,
            tables: Rc::clone(&self.transition_tables),
        })
    }

    /// Types and values of `$1..$n` (the routine's parameters).
    pub fn param_values(&self) -> (Vec<TypeId>, Vec<Datum>) {
        let vars = self.vars.borrow();
        let mut t = Vec::with_capacity(self.param_slots.len());
        let mut v = Vec::with_capacity(self.param_slots.len());
        for &i in &self.param_slots {
            t.push(vars[i].ty);
            v.push(vars[i].outer_value());
        }
        (t, v)
    }

    /// A STABLE or IMMUTABLE function may only run read-only statements (PG `CommandIsReadOnly`).
    fn check_read_only(&self, stmt: &BoundStatement) -> Result<()> {
        if !self.read_only {
            return Ok(());
        }
        let read_only = match stmt {
            BoundStatement::Query(q) => {
                q.locking.is_empty() && !q.ctes.iter().any(|c| matches!(c.body, pgarbor_sql::ir::CteBody::Modify(_)))
            }
            _ => false,
        };
        if read_only {
            return Ok(());
        }
        // PG names the statement as CreateCommandName does: a locking SELECT is "SELECT FOR UPDATE" and so on.
        let command = match stmt {
            BoundStatement::Query(q) => pgarbor_plan::cte::read_only_violation(q).map_or_else(|| stmt.tag(), String::from),
            _ => stmt.tag(),
        };
        Err(not_read_only(&command))
    }

    /// Ask the execution that follows only to open its query when that is the one of a cursor or a loop, and note
    /// whether its plan can be read backwards.
    fn announce_opening(&mut self, cx: &mut ExecContext, plan: Option<&pgarbor_plan::Plan>) {
        if std::mem::take(&mut self.opening_cursor) {
            cx.stmt.cursor_backward = plan.is_some_and(|p| p.root.supports_backward_scan());
            cx.stmt.cursor_source = None;
            cx.stmt.for_cursor = true;
        }
    }

    /// Whether `stmt` is an EXPLAIN opened for a cursor or a loop. PG plans what it explains when the portal
    /// runs, outside SPI, so its errors carry no `SQL statement` line.
    fn opens_explain(&self, stmt: &BoundStatement) -> bool {
        self.opening_cursor && matches!(stmt, BoundStatement::Explain(_))
    }

    /// Bind one statement of the body, or reuse its earlier binding while that still holds: PG keeps
    /// the analyzed statement for the session (`plancache.c`), so a constant such as `'now'` keeps
    /// the value of the first execution. Only queries and data changes are kept. `site` tells equal
    /// texts at different places of the body apart.
    ///
    /// The session's record of the analysis decides: without one, or once a catalog change on
    /// something the statement uses has invalidated it, the binding goes too and both are made anew.
    fn bind_kept(
        &self,
        cx: &mut ExecContext,
        raw: &RawStatement,
        text: &str,
        site: usize,
        ptypes: &[TypeId],
    ) -> Result<(Rc<BindOutput>, Rc<VarHook>, Option<Rc<KeptStatement>>)> {
        let (transform, first) = self.null_equals(cx, text, site, ptypes)?;
        // A bound transition table holds the rows of one firing, and its name may hide a table: such
        // a trigger function binds afresh every time.
        let keep = self.transition_tables.is_empty() && !discard_caches(cx);
        let kept = self.statements(cx);
        if first.is_some() || !keep {
            if let Some(m) = kept.bound.borrow_mut().get_mut(&site) {
                m.remove(text);
            }
        }
        let earlier = keep.then(|| kept.bound.borrow().get(&site).and_then(|m| m.get(text)).cloned()).flatten();
        if let Some(k) = earlier {
            let env = &cx.se.env;
            let same_env = env.binds_like(&k.context)
                || (k.env_key.matches(env) && {
                    let new_snap = env.snapshot();
                    let old_snap = k.snapshot.borrow().clone();
                    let inv = invalidation::diff(&old_snap, new_snap);
                    // Use the cached plan's PG 18.7 dependency set when available so folded
                    // composite `Const` values survive `ALTER TYPE`/`ALTER TABLE` like PG.
                    let stale = match k.cached_plan.borrow().as_ref() {
                        Some(cp) => invalidation::plan_is_stale(&cp.deps, &inv, &old_snap, new_snap),
                        None => invalidation::plan_is_stale(&k.query_deps, &inv, &old_snap, new_snap),
                    };
                    if !stale {
                        *k.snapshot.borrow_mut() = new_snap.clone();
                    }
                    !stale
                });
            if same_env && k.transform == transform && k.params == ptypes {
                let hook = self.make_hook();
                if hook.replay(&k.lookups) {
                    spi::lock_views(cx, &k.bound)?;
                    return Ok((Rc::clone(&k.bound), hook, Some(k)));
                }
            }
        }
        let hook = self.make_hook();
        let dynhook: Rc<dyn PlVarHook> = hook.clone();
        let (bound, other_branch) = spi::analyze_tracking_branches(cx, raw, ptypes, dynhook, transform)?;
        let query_deps = if first.is_some() || (keep && bound.statement.is_plannable() && !other_branch) {
            Some(plan_deps(cx, &bound)?)
        } else {
            None
        };
        // An analysis that failed is done afresh, under the setting of that time.
        if let Some((key, search_path)) = first {
            let deps = match &query_deps {
                Some(d) => d.clone(),
                None => plan_deps(cx, &bound)?,
            };
            let analysis = PlAnalysis {
                search_path,
                transform_null_equals: transform,
                snapshot: cx.se.env.snapshot().clone(),
                deps,
            };
            cx.se.services.plpgsql_analyzed(key, analysis);
        }
        let bound = Rc::new(bound);
        let stored = if keep && bound.statement.is_plannable() && !other_branch {
            let statement = Rc::new(KeptStatement {
                context: cx.se.env.binding_context(),
                env_key: BoundEnvKey::of(&cx.se.env),
                snapshot: RefCell::new(cx.se.env.snapshot().clone()),
                query_deps: query_deps.unwrap_or_default(),
                transform,
                params: ptypes.to_vec(),
                lookups: hook.lookups.take(),
                bound: Rc::clone(&bound),
                cached_plan: RefCell::new(None),
            });
            kept.bound.borrow_mut().entry(site).or_default().insert(text.to_string(), Rc::clone(&statement));
            Some(statement)
        } else {
            None
        };
        spi::lock_views(cx, &bound)?;
        Ok((bound, hook, stored))
    }

    /// The `transform_null_equals` to analyse a statement of the body under. PG analyses it once per
    /// session and keeps the plan, so the setting stays as it was then, until the resolved search path
    /// changes, a catalog change invalidates the statement or the plans are discarded. As in
    /// PostgreSQL's function cache, each set of input types and each trigger has its own plans. Also
    /// returns what to remember a first analysis by.
    fn null_equals(
        &self,
        cx: &ExecContext,
        text: &str,
        site: usize,
        ptypes: &[TypeId],
    ) -> Result<(bool, Option<(PlStatementKey, PlSearchPath)>)> {
        // Only a `= NULL` can tell the two settings apart. A DO block is compiled anew each time.
        if self.fn_oid == Oid::default() || !text.to_ascii_lowercase().contains("null") {
            return Ok((spi::transform_null_equals(cx), None));
        }
        let mut body = DefaultHasher::new();
        crate::plfunc::lookup(cx, self.fn_oid)?.body.hash(&mut body);
        let key = PlStatementKey {
            function: self.fn_oid,
            body: body.finish(),
            arg_types: ptypes.to_vec(),
            trigger: self.trigger_oid,
            site,
            text: text.to_string(),
        };
        let path = cx.se.env.path();
        let search_path = (path.effective_for_relations.clone(), path.creation_namespace);
        Ok(match cx.se.services.plpgsql_analysis(&key, &search_path, cx.se.env.snapshot()) {
            Some(analyzed) => (analyzed, None),
            None => (spi::transform_null_equals(cx), Some((key, search_path))),
        })
    }

    /// The parse of one statement of the body.
    fn parsed(&self, cx: &ExecContext, text: &str, site: usize) -> Result<Rc<Vec<RawStatement>>> {
        if spi::lexing(cx).standard_conforming_strings {
            return parse_cached(cx, text);
        }
        let mut body = DefaultHasher::new();
        if self.fn_oid != 0 {
            crate::plfunc::lookup(cx, self.fn_oid)?.body.hash(&mut body);
        }
        let key = (body.finish(), site, text.to_string());
        let kept = self.statements(cx);
        if let Some(parsed) = kept.parsed.borrow().get(&key) {
            return Ok(Rc::clone(parsed));
        }
        let parsed = parse_cached(cx, text)?;
        kept.parsed.borrow_mut().insert(key, Rc::clone(&parsed));
        Ok(parsed)
    }

    /// The kept statements of this function; those of a DO block last as long as its run.
    fn statements(&self, cx: &ExecContext) -> Rc<KeptStatements> {
        Rc::clone(self.statements.get_or_init(|| {
            if self.fn_oid == 0 {
                return Rc::default();
            }
            // As in PostgreSQL's function cache, each trigger and each set of input types has its own.
            let key = (cx.se.services.backend_pid(), self.fn_oid, self.trigger_oid, self.param_values().0, self.collation);
            KEPT.with(|k| Rc::clone(k.borrow_mut().entry(key).or_default()))
        }))
    }

    /// [`Self::run_once`], with the catalog as it is by now ([`spi::run_current`]).
    fn run_bound_text(
        &mut self,
        cx: &mut ExecContext,
        text: &str,
        site: usize,
        decorate: &dyn Fn(PgError, bool) -> PgError,
        check: &dyn Fn(&BoundStatement) -> Result<()>,
    ) -> Result<(SpiResult, bool)> {
        self.run_in_transaction(cx, &mut |interp, cx| interp.run_once(cx, text, site, decorate, check))
    }

    /// Run one statement. Only a routine that may end its transaction has snapshots that the query around it does not
    /// read under.
    fn run_in_transaction<T>(
        &mut self,
        cx: &mut ExecContext,
        run: &mut dyn FnMut(&mut Self, &mut ExecContext) -> Result<T>,
    ) -> Result<T> {
        if self.atomic {
            return run(self, cx);
        }
        let opening = self.opening_cursor;
        spi::run_current(cx, &mut |cx| {
            self.opening_cursor = opening;
            run(self, cx)
        })
    }

    /// Bind (with variables), plan and execute one statement; `decorate` labels errors.
    /// Returns the result and whether the statement was a simple expression.
    fn run_once(
        &mut self,
        cx: &mut ExecContext,
        text: &str,
        site: usize,
        decorate: &dyn Fn(PgError, bool) -> PgError,
        check: &dyn Fn(&BoundStatement) -> Result<()>,
    ) -> Result<(SpiResult, bool)> {
        let raws = self.parsed(cx, text, site).map_err(|e| decorate(e, true))?;
        if raws.len() != 1 {
            let e = PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement");
            return Err(decorate(e, true));
        }
        if self.read_only {
            return self.run_parsed(cx, &raws[0], text, site, decorate, check);
        }
        let opening = self.opening_cursor;
        spi::in_own_snapshot(cx, |cx| {
            self.opening_cursor = opening;
            self.run_parsed(cx, &raws[0], text, site, decorate, check)
        })
    }

    /// [`Self::run_bound_text`] of the parsed statement, under the current snapshot.
    fn run_parsed(
        &mut self,
        cx: &mut ExecContext,
        raw: &RawStatement,
        text: &str,
        site: usize,
        decorate: &dyn Fn(PgError, bool) -> PgError,
        check: &dyn Fn(&BoundStatement) -> Result<()>,
    ) -> Result<(SpiResult, bool)> {
        let (ptypes, pvalues) = self.param_values();
        let (bound, hook, kept_stmt) = self.bind_kept(cx, raw, text, site, &ptypes).map_err(|e| decorate(e, true))?;
        // A transaction statement is refused before it runs, so the error carries no `SQL statement` line.
        if matches!(&bound.statement, BoundStatement::Transaction(t) if !matches!(t, TransactionStmt::SetTransaction(_))) {
            return Err(spi::unsupported_transaction_command());
        }
        check(&bound.statement).map_err(|e| decorate(e, true))?;
        self.check_read_only(&bound.statement).map_err(|e| decorate(e, true))?;
        self.last_refs = hook.referenced();
        let simple = is_simple(&bound.statement);
        let mut types = spi::merged_types(&ptypes, &bound.param_types);
        types.truncate(ptypes.len().max(bound.param_types.len()));
        while types.len() < ptypes.len() {
            types.push(TypeId::UNKNOWN);
        }
        let mut values = pvalues;
        spi::pad_params(&bound.statement, &mut values, types.len());
        for (t, v) in hook.extra.borrow().iter() {
            types.push(*t);
            values.push(v.clone());
        }
        // PG plans a statement that is not a simple expression with the variables' current values as constants
        // (custom plan), so a strict operator on a NULL variable leaves its other side unevaluated.
        let folded = (!simple).then_some(values.as_slice());
        let explain = self.opens_explain(&bound.statement);
        let labelled = |e: PgError, add: bool| if explain && e.position.is_none() { e } else { decorate(e, add) };
        // Cache generic plans (no variable values folded) so folded composite constants keep their
        // original attribute stamps across unrelated/rowtype ALTERs per PG 18.7 plancache.c.
        let cacheable = kept_stmt.is_some() && !explain && !discard_caches(cx) && (simple || values.is_empty());
        let reused_plan = if cacheable {
            kept_stmt.as_ref().and_then(|k| {
                let mut slot = k.cached_plan.borrow_mut();
                let cp = slot.as_mut()?;
                let role_ok = cp.plan_role.is_none_or(|r| r == cx.se.env.current_user());
                let new_snap = cx.se.env.snapshot();
                let stats_same = cp.snapshot.data().stats_stamp == new_snap.data().stats_stamp;
                let inv = invalidation::diff(&cp.snapshot, new_snap);
                let valid = role_ok
                    && stats_same
                    && cp.types == types
                    && !invalidation::plan_is_stale(&cp.deps, &inv, &cp.snapshot, new_snap);
                if valid {
                    cp.snapshot = new_snap.clone();
                    Some(Rc::clone(&cp.plan))
                } else {
                    *slot = None;
                    None
                }
            })
        } else {
            None
        };
        let plan = match reused_plan {
            Some(p) => Some(p),
            None => {
                let built = spi::plan_custom(cx, &bound.statement, &types, folded)
                    .map_err(|e| labelled(e, true))?
                    .map(Rc::new);
                if cacheable {
                    if let (Some(k), Some(p)) = (kept_stmt.as_ref(), built.as_ref()) {
                        let deps = merge_views(p.deps.clone(), &bound.views);
                        *k.cached_plan.borrow_mut() = Some(CachedPlPlan {
                            plan: Rc::clone(p),
                            types: types.clone(),
                            plan_role: p.depends_on_role.then(|| cx.se.env.current_user()),
                            snapshot: cx.se.env.snapshot().clone(),
                            deps,
                        });
                    }
                }
                built
            }
        };
        self.announce_opening(cx, plan.as_deref());
        let r = spi::execute_bound(cx, &bound.statement, plan.as_deref(), &types, &values);
        cx.stmt.for_cursor = false;
        let r = r.map_err(|e| labelled(e, false || !simple))?;
        Ok((r, simple))
    }

    /// Evaluate a select list of PL/pgSQL expressions in one query (`SELECT <list>`, PG `read_cursor_args`):
    /// one value and type per column, in order. Errors name the whole list as the expression.
    pub fn eval_select_list(&mut self, cx: &mut ExecContext, e: &PlSql) -> Result<Vec<(Datum, TypeId)>> {
        let text = format!("SELECT {}", e.text);
        let label = format!("PL/pgSQL expression \"{}\"", e.text);
        let qt = e.text.clone();
        let decorate_label = label.clone();
        let decorate = move |mut err: PgError, add: bool| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p.saturating_sub(7).max(1));
                err.internal_query = Some(qt.clone());
                return err;
            }
            if add {
                err.with_context_line(decorate_label.clone())
            } else {
                err
            }
        };
        let mark = cx.se.notices.borrow().len();
        let (r, simple) = self.run_bound_text(cx, &text, e.offset, &decorate, &|stmt| {
            if !matches!(stmt, BoundStatement::Query(_)) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "query is not a SELECT"));
            }
            Ok(())
        })?;
        rebase_expr_notices(cx, mark, &text, &e.text, 0);
        if !simple {
            annotate_notices(cx, mark, &label);
        }
        match r.rows.len() {
            0 => Ok(r.columns.iter().map(|c| (Datum::Null, c.type_id)).collect()),
            1 => {
                let row = r.rows.into_iter().next().unwrap_or_default();
                Ok(row.into_iter().zip(r.columns.iter().map(|c| c.type_id)).collect())
            }
            _ => Err(PgError::new(SqlState::CARDINALITY_VIOLATION, "query returned more than one row").with_context_line(format!("query: {}", e.text))),
        }
    }

    /// Evaluate a PL/pgSQL expression (`SELECT <expr>`): one column, at most one row (NULL when none).
    pub fn eval_expr(&mut self, cx: &mut ExecContext, e: &PlSql, assign: Option<&PlSql>) -> Result<(Datum, TypeId)> {
        let kind = match assign {
            Some(full) => ExprKind::Assign { full },
            None => ExprKind::Expr,
        };
        let text = format!("SELECT {}", e.text);
        let (query_text, prefix_chars): (String, i64) = match kind {
            ExprKind::Expr => (e.text.clone(), 0),
            ExprKind::Assign { full } => {
                let pre = e.offset.saturating_sub(full.offset);
                let chars = full.text.get(..pre.min(full.text.len())).map(|s| s.chars().count()).unwrap_or(0);
                (full.text.clone(), chars as i64)
            }
        };
        let label = match kind {
            ExprKind::Expr => format!("PL/pgSQL expression \"{}\"", query_text),
            ExprKind::Assign { .. } => format!("PL/pgSQL assignment \"{}\"", query_text),
        };
        let qt = query_text.clone();
        let decorate = move |mut err: PgError, add: bool| -> PgError {
            if let Some(p) = err.position.take() {
                let ip = p as i64 - 7 + prefix_chars;
                err.internal_position = Some(ip.max(1) as u32);
                err.internal_query = Some(qt.clone());
                return err;
            }
            if add {
                err.with_context_line(label.clone())
            } else {
                err
            }
        };
        let mark = cx.se.notices.borrow().len();
        let res = self.run_bound_text(cx, &text, e.offset, &decorate, &|stmt| {
            if !matches!(stmt, BoundStatement::Query(_)) {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "query is not a SELECT"));
            }
            Ok(())
        });
        rebase_expr_notices(cx, mark, &text, &query_text, prefix_chars);
        let (r, simple) = match res {
            Ok(x) => x,
            Err(e) => return Err(e),
        };
        if !simple {
            let label2 = match kind {
                ExprKind::Expr => format!("PL/pgSQL expression \"{}\"", query_text),
                ExprKind::Assign { .. } => format!("PL/pgSQL assignment \"{}\"", query_text),
            };
            annotate_notices(cx, mark, &label2);
        }
        if r.columns.len() != 1 {
            let n = r.columns.len();
            return Err(match kind {
                ExprKind::Assign { full } => PgError::new(SqlState::SYNTAX_ERROR, format!("assignment source returned {n} column{}", if n == 1 { "" } else { "s" }))
                    .with_context_line(format!("PL/pgSQL assignment \"{}\"", full.text)),
                ExprKind::Expr => PgError::new(SqlState::SYNTAX_ERROR, format!("query returned {n} column{}", if n == 1 { "" } else { "s" }))
                    .with_context_line(format!("query: {}", query_text)),
            });
        }
        let ty = r.columns[0].type_id;
        match r.rows.len() {
            0 => Ok((Datum::Null, ty)),
            1 => {
                let mut rows = r.rows;
                let v = rows.pop().and_then(|mut row| row.pop()).unwrap_or(Datum::Null);
                Ok((v, ty))
            }
            _ => Err(PgError::new(SqlState::CARDINALITY_VIOLATION, "query returned more than one row")
                .with_context_line(format!("query: {}", query_text))),
        }
    }

    /// Evaluate a boolean condition (NULL = false).
    pub fn eval_cond(&mut self, cx: &mut ExecContext, e: &PlSql) -> Result<bool> {
        let (v, t) = self.eval_expr(cx, e, None)?;
        let v = if t.oid == oids::BOOL { v } else { crate::plfunc::coerce_value(cx, v, t, TypeId::BOOL)? };
        Ok(matches!(v, Datum::Bool(true)))
    }

    /// Run a static SQL statement of the body (variables bound); errors and notices get the
    /// `SQL statement "<text>"` line (or `internal_query` when positioned).
    pub fn run_sql(&mut self, cx: &mut ExecContext, text: &str, site: usize, check: &dyn Fn(&BoundStatement) -> Result<()>) -> Result<SpiResult> {
        let qt = text.to_string();
        let decorate = move |mut err: PgError, _add: bool| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p);
                err.internal_query = Some(qt.clone());
                return err;
            }
            err.with_context_line(format!("SQL statement \"{}\"", qt))
        };
        let mark = cx.se.notices.borrow().len();
        let r = self.run_bound_text(cx, text, site, &decorate, check);
        annotate_notices(cx, mark, &format!("SQL statement \"{}\"", text));
        Ok(r?.0)
    }

    /// CALL inside PL/pgSQL: bind the statement and return, in declared order, the variable that
    /// receives each OUT / INOUT argument. An argument that is not a variable is 42601 (PG
    /// `make_callstmt_target`); this is checked before the procedure runs.
    pub fn call_targets(&mut self, cx: &mut ExecContext, sql: &PlSql) -> Result<Vec<VarRef>> {
        let text = sql.text.as_str();
        let qt = text.to_string();
        let decorate = move |mut err: PgError| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p);
                err.internal_query = Some(qt.clone());
                return err;
            }
            err.with_context_line(format!("SQL statement \"{}\"", qt))
        };
        let raws = parse_cached(cx, text).map_err(&decorate)?;
        let [raw] = raws.as_slice() else {
            return Err(decorate(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement")));
        };
        let (ptypes, _) = self.param_values();
        let (bound, hook, _) = self.bind_kept(cx, raw, text, sql.offset, &ptypes).map_err(&decorate)?;
        let BoundStatement::Call(call) = &bound.statement else {
            return Err(PgError::internal("CALL target is not a CALL statement"));
        };
        let proc_args = crate::plfunc::lookup(cx, call.procedure)?;
        // Each OUT / INOUT parameter as the errors name it: by name, else by its 1-based position.
        let labels: Vec<String> = proc_args
            .args
            .iter()
            .enumerate()
            .filter(|(_, a)| matches!(a.mode, pgarbor_catalog::model::ArgMode::Out | pgarbor_catalog::model::ArgMode::InOut))
            .map(|(i, a)| if a.name.is_empty() { (i + 1).to_string() } else { format!("\"{}\"", a.name) })
            .collect();
        let refs = hook.refs.borrow();
        let vars = self.vars.borrow();
        let mut targets = Vec::with_capacity(call.outputs.len());
        for (label, arg) in labels.iter().zip(call.outputs.iter()) {
            // `$1..$base` name the routine's own parameters; higher slots are the hook's variables.
            let var = match arg.kind {
                pgarbor_sql::ir::ExprKind::Param(p) => match p.checked_sub(hook.base + 1) {
                    Some(i) => refs.get(i as usize).map(|(r, _)| r.clone()),
                    None => p.checked_sub(1).and_then(|i| self.param_slots.get(i as usize)).map(|&i| VarRef::Var(i)),
                },
                _ => None,
            };
            let Some(v) = var else {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("procedure parameter {label} is an output parameter but corresponding argument is not writable"),
                ));
            };
            // PG `exec_check_assignable`: a CONSTANT variable, or a field of one, is not a target.
            let (VarRef::Var(idx) | VarRef::Field(idx, _)) = &v;
            if let Some(var) = vars.get(*idx).filter(|var| var.constant) {
                return Err(PgError::new(
                    SqlState::from_code("22005").unwrap_or(SqlState::SYNTAX_ERROR),
                    format!("variable \"{}\" is declared CONSTANT", var.name),
                ));
            }
            targets.push(v);
        }
        Ok(targets)
    }

    /// Run dynamic SQL (EXECUTE): no variables, `$n` = the USING values.
    pub fn run_dynamic(&mut self, cx: &mut ExecContext, text: &str, using: &[(Datum, TypeId)], check: &dyn Fn(&BoundStatement) -> Result<()>) -> Result<SpiResult> {
        let decorate = |mut err: PgError| -> PgError {
            if let Some(p) = err.position.take() {
                err.internal_position = Some(p);
                err.internal_query = Some(text.to_string());
                return err;
            }
            err.with_context_line(format!("SQL statement \"{}\"", text))
        };
        // PG runs dynamic SQL atomically: a CALL or DO in it may not end the transaction.
        cx.stmt.nonatomic = false;
        let mark = cx.se.notices.borrow().len();
        let types: Vec<TypeId> = using.iter().map(|(_, t)| *t).collect();
        let values: Vec<Datum> = using.iter().map(|(v, _)| v.clone()).collect();
        let r = self.run_in_transaction(cx, &mut |interp, cx| {
            let (opening, read_only) = (interp.opening_cursor, interp.read_only);
            let mut run = |cx: &mut ExecContext| -> Result<SpiResult> {
                interp.opening_cursor = opening;
                if let Some(command) = crate::cursor_commands::parse(cx, text).map_err(decorate)? {
                    // A query that opens a cursor must return rows: PG `_SPI_cursor_open` refuses a cursor command first.
                    if opening {
                        let tag = crate::cursor_commands::name(&command);
                        return Err(decorate(PgError::new(SqlState(*b"42P11"), format!("cannot open {tag} query as cursor"))));
                    }
                    if interp.read_only {
                        return Err(decorate(not_read_only(crate::cursor_commands::name(&command))));
                    }
                    let hook = Rc::new(DynamicHook(Rc::clone(&interp.transition_tables), types.len() as u32, RefCell::default()));
                    return crate::cursor_commands::run(cx, &command, text, hook, using).map_err(decorate);
                }
                let raws = parse_cached(cx, text).map_err(decorate)?;
                if raws.len() > 1 {
                    return Err(decorate(PgError::new(SqlState::SYNTAX_ERROR, "cannot insert multiple commands into a prepared statement")));
                }
                let Some(raw) = raws.first() else {
                    return Ok(SpiResult::default());
                };
                // A `$n` beyond the USING values is 42P02.
                let dynhook = Rc::new(DynamicHook(Rc::clone(&interp.transition_tables), types.len() as u32, RefCell::default())) as Rc<dyn PlVarHook>;
                let mut bound = spi::bind(cx, raw, &types, Some(dynhook)).map_err(decorate)?;
                // Utility DDL is analysed without parameters: `$1` in a DEFAULT or CHECK is 42P02.
                // Neither are the arguments of EXECUTE.
                if !types.is_empty()
                    && matches!(
                        bound.statement,
                        BoundStatement::CreateTable(_) | BoundStatement::AlterTable(_) | BoundStatement::CreateIndex(_) | BoundStatement::CreateView(_) | BoundStatement::Execute(_)
                    )
                {
                    bound = spi::bind(cx, raw, &[], Some(Rc::new(NoParams))).map_err(decorate)?;
                }
                // PL/pgSQL's refusal, not the statement's error: no `SQL statement` line.
                if matches!(bound.statement, BoundStatement::Execute(_)) {
                    interp.check_read_only(&bound.statement).map_err(decorate)?;
                    let Some(prepared) = crate::execute_prepared::resolve(cx, &bound.statement).map_err(decorate)? else {
                        return Err(PgError::internal("EXECUTE without a prepared statement"));
                    };
                    if opening && !crate::plpgsql::stmt::stmt_returns_rows(&prepared.statement) {
                        let message = "cannot open EXECUTE query as cursor";
                        return Err(PgError::new(SqlState(*b"42P11"), message));
                    }
                    // What it runs is what has to return rows.
                    check(&prepared.statement)?;
                    let plan = prepared.plan(cx).map_err(decorate)?;
                    interp.announce_opening(cx, plan.as_ref());
                    let r = prepared.run(cx, plan.as_ref());
                    cx.stmt.for_cursor = false;
                    return r.map_err(decorate);
                }
                check(&bound.statement)?;
                interp.check_read_only(&bound.statement).map_err(decorate)?;
                let explain = interp.opens_explain(&bound.statement);
                let labelled = |e: PgError| if explain && e.position.is_none() { e } else { decorate(e) };
                let ptypes = spi::merged_types(&types, &bound.param_types);
                let mut vals = values.clone();
                spi::pad_params(&bound.statement, &mut vals, ptypes.len());
                let plan = spi::plan(cx, &bound.statement, &ptypes).map_err(labelled)?;
                interp.announce_opening(cx, plan.as_ref());
                let r = spi::execute_bound(cx, &bound.statement, plan.as_ref(), &ptypes, &vals);
                cx.stmt.for_cursor = false;
                r.map_err(labelled)
            };
            if read_only { run(cx) } else { spi::in_own_snapshot(cx, run) }
        });
        annotate_notices(cx, mark, &format!("SQL statement \"{}\"", text));
        r
    }

    /// The CONTEXT line of this frame for the current error site.
    pub fn site_line(&self) -> String {
        match &self.err_site {
            ErrSite::Stmt { line, what } => format!("PL/pgSQL function {} line {} at {}", self.sig, line, what),
            ErrSite::Text(t) => format!("PL/pgSQL function {} {}", self.sig, t),
            ErrSite::None => format!("PL/pgSQL function {}", self.sig),
        }
    }

    /// Attribute notices raised since the last flush to the current site.
    pub fn flush_notices(&mut self, cx: &ExecContext) {
        let line = self.site_line();
        let len = cx.se.notices.borrow().len();
        if self.notice_mark < len {
            annotate_notices(cx, self.notice_mark, &line);
        }
        self.notice_mark = len;
    }
}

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
