//! `Interp` statement binding, caching, and execution helpers for [`super`].
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use pgarbor_catalog::invalidation;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::plhook::{PlConflict, PlVarHook};
use pgarbor_sql::ir::{BoundStatement, TransactionStmt};
use pgarbor_sql::plpgsql::VarConflict;
use pgarbor_sql::RawStatement;
use pgarbor_types::{Datum, TypeId};

use super::super::state::Interp;
use super::{
    discard_caches, is_simple, merge_views, not_read_only, parse_cached, plan_deps,
    BoundEntry, BoundEnvKey, CachedPlPlan, KeptStatement, KeptStatements, VarHook, KEPT,
};
use crate::context::{ExecContext, PlAnalysis, PlSearchPath, PlStatementKey};
use crate::spi::{self, SpiResult};

#[path = "hook_interp_eval.rs"]
mod eval;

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
    ) -> Result<BoundEntry> {
        let (transform, first) = self.null_equals(cx, text, site, ptypes)?;
        // A bound transition table holds the rows of one firing, and its name may hide a table: such
        // a trigger function binds afresh every time.
        let keep = self.transition_tables.is_empty() && !discard_caches(cx);
        let kept = self.statements(cx);
        if (first.is_some() || !keep)
            && let Some(m) = kept.bound.borrow_mut().get_mut(&site) {
                m.remove(text);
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
    fn parsed(&self, cx: &ExecContext, text: &str, site: usize) -> Result<Rc<[RawStatement]>> {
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
                if cacheable
                    && let (Some(k), Some(p)) = (kept_stmt.as_ref(), built.as_ref()) {
                        let deps = merge_views(p.deps.clone(), &bound.views);
                        *k.cached_plan.borrow_mut() = Some(CachedPlPlan {
                            plan: Rc::clone(p),
                            types: types.clone(),
                            plan_role: p.depends_on_role.then(|| cx.se.env.current_user()),
                            snapshot: cx.se.env.snapshot().clone(),
                            deps,
                        });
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
}
