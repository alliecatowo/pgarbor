//! Procedural-language variable references (PG `p_pre_columnref_hook` / `p_post_columnref_hook`, used by
//! PL/pgSQL `plpgsql_pre_column_ref` / `plpgsql_post_column_ref` and SQL functions `sql_fn_post_column_ref`).
//!
//! A statement bound with [`bind_with_hook`] consults the hook for every column reference of THAT
//! statement (text bound internally while expanding views or stored expressions is not affected, see
//! [`suspend`]). The hook answers whether `qualifier.name` names a variable of the
//! calling routine and, if so, the expression standing for it (normally `$n` of the variable's type).
//!
//! Resolution order (`PlConflict`):
//! * `Error` (PL/pgSQL default `#variable_conflict error`): a name that is BOTH a column and a variable is
//!   42702 `column reference "x" is ambiguous` with DETAIL `It could refer to either a PL/pgSQL variable or
//!   a table column.`; a variable only -> the variable; a column only -> the column.
//! * `UseVariable`: the variable wins before columns are searched.
//! * `UseColumn` (PL/pgSQL `#variable_conflict use_column`, SQL functions): columns win; the variable is
//!   used only when no column matches.
use pgarbor_types::TypeEnv;
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::Statement;

use super::context::{BindContext, BindOutput};
use crate::extra_stmt::ExtraStatement;
use crate::ir::{BoundExpr, TransitionTable};
use crate::parser::{Parsed, RawStatement};
use crate::source::SourceMap;

/// Who wins when a name is both a column and a variable (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlConflict {
    Error,
    UseVariable,
    UseColumn,
}

/// Variable lookup supplied by the procedural-language executor.
pub trait PlVarHook {
    /// `qualifier.name` (qualifier possibly empty; all parts already folded) names a variable: the
    /// expression for it. `Ok(None)` = not a variable. Errors (e.g. a record variable that is not
    /// assigned yet, 55000) propagate.
    fn resolve(&self, qualifier: &[String], name: &str, pos: Option<u32>) -> Result<Option<BoundExpr>>;
    /// Conflict rule (module docs).
    fn conflict(&self) -> PlConflict;
    /// Number of `$n` parameters; a higher number is 42P02 `there is no parameter $n`. `None`: no limit.
    fn param_count(&self) -> Option<u32> {
        None
    }
    /// Collation of the call, which the collatable parameters have instead of that of their type (PG
    /// `sql_fn_make_param`). 0: none.
    fn call_collation(&self) -> Oid {
        0
    }
    /// The collation `$number` has of its own (a PL/pgSQL variable declared with `COLLATE`). `None`: that
    /// of the call, else of its type.
    fn param_collation(&self, _number: u32, _env: &dyn TypeEnv) -> Option<Oid> {
        None
    }
    /// The statement is bound to be stored as text (see `Binder::storing_definition`).
    fn storing_definition(&self) -> bool {
        false
    }
    /// `variable.field` reads a field of a composite variable (PG `sql_fn_post_column_ref`; PL/pgSQL
    /// resolves its record fields itself).
    fn composite_params(&self) -> bool {
        false
    }
    /// The transition table the running trigger function calls `name`.
    fn transition_table(&self, _name: &str) -> Option<TransitionTable> {
        None
    }
    /// A transition table that [`Self::transition_table`] has handed out.
    fn used_transition_table(&self) -> Option<String> {
        None
    }
    /// Routine definition validation is parse analysis, not arbiter index planning.
    fn defer_arbiter_inference(&self) -> bool {
        self.storing_definition()
    }
}

struct Active {
    /// The statement the hook serves; null while no statement has one ([`suspend`]).
    src: *const SourceMap,
    /// `None` with a `src`: a utility statement of a routine ([`is_analyzed`]).
    hook: Option<Rc<dyn PlVarHook>>,
}

impl Active {
    fn serves(&self, src: &SourceMap) -> bool {
        self.hook.is_some() && std::ptr::eq(self.src, src)
    }
}

thread_local! {
    static ACTIVE: RefCell<Vec<Active>> = const { RefCell::new(Vec::new()) };
}

/// Pops the hook frame even when binding fails.
#[must_use]
pub(super) struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|a| {
            a.borrow_mut().pop();
        });
    }
}

/// Bind `stmt` (like [`super::bind`]) with `hook` resolving variable references (module docs).
pub fn bind_with_hook(stmt: &RawStatement, ctx: &BindContext, hook: Rc<dyn PlVarHook>) -> Result<BindOutput> {
    let hook = is_analyzed(&stmt.parsed).then_some(hook);
    // `src` is only compared by address, never dereferenced.
    ACTIVE.with(|a| a.borrow_mut().push(Active { src: &*stmt.source as *const SourceMap, hook }));
    let _guard = Guard;
    super::dispatch::bind_statement(stmt, ctx)
}

/// Whether parse analysis transforms the expressions of `stmt` (PG `transformStmt`). Those of the other
/// utility statements (a CHECK, a default, a view's query, ...) are transformed when the statement runs,
/// where neither the variables nor the `$n` of the routine are known.
pub fn is_analyzed(stmt: &Parsed) -> bool {
    match stmt {
        Parsed::Ast(ast) => match &**ast {
            Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
            | Statement::Explain { .. }
            | Statement::Call(_) => true,
            Statement::CreateTable(ct) => ct.query.is_some(),
            Statement::CreateView(v) => v.materialized,
            _ => false,
        },
        Parsed::Extra(ExtraStatement::CreateTableAsExecute { .. }) => true,
        Parsed::Extra(_) => false,
    }
}

/// Bind `f` with neither variables nor `$n` in scope: the arguments of an `EXECUTE` inside `EXPLAIN` or
/// `CREATE TABLE AS`, which are transformed when it runs.
pub(crate) fn without_variables<T>(src: &SourceMap, f: impl FnOnce() -> T) -> T {
    if !hook_active(src) {
        return f();
    }
    ACTIVE.with(|a| a.borrow_mut().push(Active { src, hook: None }));
    let _guard = Guard;
    f()
}

/// Run `f` for a statement of a simple Query message, which PostgreSQL analyzes with no parameter
/// types and no values (`pg_analyze_and_rewrite_fixedparams` with zero parameters): every `$n` is
/// 42P02 `there is no parameter $n` at parse analysis. The frame has no hook, so no name is a variable.
pub fn no_parameters<T>(src: &SourceMap, f: impl FnOnce() -> T) -> T {
    ACTIVE.with(|a| a.borrow_mut().push(Active { src, hook: None }));
    let _guard = Guard;
    f()
}

/// No name is a variable until the result is dropped: stored text is being bound
/// ([`super::context::Binder::in_stored_text`]).
pub(super) fn suspend() -> Guard {
    ACTIVE.with(|a| a.borrow_mut().push(Active { src: std::ptr::null(), hook: None }));
    Guard
}

/// Run `f` with the hook active for the statement whose source is `src`, if any.
fn with_hook<T>(src: &SourceMap, f: impl FnOnce(&dyn PlVarHook) -> Result<Option<T>>) -> Result<Option<T>> {
    let hook = ACTIVE.with(|a| {
        a.borrow().last().filter(|act| act.serves(src)).and_then(|act| act.hook.clone())
    });
    match hook {
        Some(h) => f(&*h),
        None => Ok(None),
    }
}

/// The transition table an unqualified `name` means in the statement with source `src`. Such a name
/// hides a table, but not a WITH item ([`PlVarHook::transition_table`]).
pub fn transition_table(src: &SourceMap, name: &str) -> Option<TransitionTable> {
    with_hook(src, |h| Ok(h.transition_table(name))).ok().flatten()
}

/// Column-reference resolution with the hook (called by `expr::resolve_name`). `column` performs the
/// ordinary column lookup (`Ok(None)` = no such column).
pub fn resolve_with_hook(
    src: &SourceMap,
    qualifier: &[String],
    name: &str,
    pos: Option<u32>,
    column: impl FnOnce() -> Result<Option<BoundExpr>>,
) -> Result<Option<BoundExpr>> {
    let mut column = Some(column);
    if !hook_active(src) {
        return match column.take() {
            Some(c) => c(),
            None => Ok(None),
        };
    }
    let var = with_hook(src, |h| Ok(Some((h.conflict(), h.resolve(qualifier, name, pos)?))))?;
    let (conflict, var) = match var {
        Some(v) => v,
        None => (PlConflict::UseColumn, None),
    };
    if conflict == PlConflict::UseVariable {
        if let Some(v) = var {
            return Ok(Some(v));
        }
    }
    let col = match column.take() {
        Some(c) => c()?,
        None => None,
    };
    match (col, var) {
        (Some(_), Some(_)) if conflict == PlConflict::Error => {
            let full = if qualifier.is_empty() { name.to_string() } else { format!("{}.{}", qualifier.join("."), name) };
            let mut e = PgError::new(SqlState::AMBIGUOUS_COLUMN, format!("column reference \"{full}\" is ambiguous"))
                .with_detail("It could refer to either a PL/pgSQL variable or a table column.");
            e.position = pos;
            Err(e)
        }
        (Some(c), _) => Ok(Some(c)),
        (None, v) => Ok(v),
    }
}

/// The SQL-function parameter that `qualifier` names, when a field of it can be read.
pub fn composite_param(src: &SourceMap, qualifier: &[String]) -> Result<Option<BoundExpr>> {
    let Some((name, outer)) = qualifier.split_last() else { return Ok(None) };
    with_hook(src, |h| if h.composite_params() { h.resolve(outer, name, None) } else { Ok(None) })
}

/// What `$n` of the statement with source `src` names when the routine around it has a variable of that
/// name: PL/pgSQL reads `$1` as the variable its first parameter is, so that `$1` and the parameter's name are
/// one and the same expression.
pub(crate) fn numbered_variable(src: &SourceMap, n: u32, pos: Option<u32>) -> Result<Option<BoundExpr>> {
    with_hook(src, |h| h.resolve(&[], &format!("${n}"), pos))
}

thread_local! {
    /// Sources whose `$n` references are not limited by the routine around them ([`unlimited_params`]).
    static UNLIMITED: RefCell<Vec<*const SourceMap>> = const { RefCell::new(Vec::new()) };
}

/// Bind `f` with `$n` references of the statement with source `src` unlimited: an `EXPLAIN (GENERIC_PLAN)`
/// is parsed with variable parameters, as PG `ExplainOneQuery` does (`pg_analyze_and_rewrite_varparams`), so
/// its `$n` need no values. Variables stay in scope.
pub(crate) fn unlimited_params<T>(src: &SourceMap, f: impl FnOnce() -> T) -> T {
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            UNLIMITED.with(|u| {
                u.borrow_mut().pop();
            });
        }
    }
    UNLIMITED.with(|u| u.borrow_mut().push(src as *const SourceMap));
    let _pop = Pop;
    f()
}

/// `$n` limit of the routine whose statement has source `src` ([`PlVarHook::param_count`]).
pub fn param_limit(src: &SourceMap) -> Option<u32> {
    if UNLIMITED.with(|u| u.borrow().last().is_some_and(|p| std::ptr::eq(*p, src))) {
        return None;
    }
    let utility = ACTIVE.with(|a| a.borrow().last().is_some_and(|act| act.hook.is_none() && std::ptr::eq(act.src, src)));
    if utility {
        return Some(0);
    }
    with_hook(src, |h| Ok(h.param_count())).ok().flatten()
}

/// [`PlVarHook::param_collation`] of the statement with source `src`.
pub fn param_collation(src: &SourceMap, number: u32, env: &dyn TypeEnv) -> Option<Oid> {
    with_hook(src, |h| Ok(h.param_collation(number, env))).ok().flatten()
}

/// Collation of the call that runs the statement with source `src` ([`PlVarHook::call_collation`]).
pub fn call_collation(src: &SourceMap) -> Oid {
    with_hook(src, |h| Ok(Some(h.call_collation()))).ok().flatten().unwrap_or(0)
}

/// Whether the statement with source `src` is bound to be stored ([`PlVarHook::storing_definition`]).
pub fn is_storing(src: &SourceMap) -> bool {
    matches!(with_hook(src, |h| Ok(Some(h.storing_definition()))), Ok(Some(true)))
}

/// Whether SQL routine validation should defer arbiter inference until execution.
pub fn defer_arbiter_inference(src: &SourceMap) -> bool {
    matches!(with_hook(src, |h| Ok(Some(h.defer_arbiter_inference()))), Ok(Some(true)))
}

/// True when a hook is active for the statement with source `src`.
pub fn hook_active(src: &SourceMap) -> bool {
    ACTIVE.with(|a| a.borrow().last().is_some_and(|act| act.serves(src)))
}
