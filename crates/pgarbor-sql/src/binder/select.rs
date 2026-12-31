//! Query expressions: `WITH ... SELECT/VALUES/set-operation ... ORDER BY ... LIMIT ...` (SQL-16).
//! PG references: `analyze.c` (`transformSelectStmt`, `transformSetOperationStmt`,
//! `transformValuesClause`, `transformStmt`), `parse_clause.c` (`transformFromClause`,
//! `transformWhereClause`, `transformLimitClause`, `transformLockingClause`), `parse_cte.c`.
//!
//! ## `bind_query(b, q, qctx)` algorithm (sqlparser `Query { with, body, order_by, limit_clause,
//! fetch, locks, .. }`)
//! 1. `b.enter(QUERY_FRAME)`. Reject non-PostgreSQL clauses: `for_clause`, `settings`, `format_clause`,
//!    `pipe_operators`, `limit_by`, MySQL `LIMIT a, b` (`OffsetCommaLimit`): 42601 at their position.
//! 2. `WITH`: `cte::bind_with(b, with, qctx.top_level)` -> `ctes` (frame popped at the end).
//! 3. Body (`SetExpr`):
//!    * `Select(sel)` -> [`bind_select_block`] with the query's ORDER BY (it needs the select scope
//!      for junk target entries), result gives `BoundSelect`, `Vec<SortKey>` and output columns.
//!    * `Values(v)` -> `values::bind_values_body` (ORDER BY by output ordinal/name only).
//!    * `SetOperation{..}` -> `setop::bind_set_operation`.
//!    * `Query(q2)` (parenthesized) -> `bind_query(q2)` and combine ORDER BY/LIMIT of the outer
//!      query (inner ORDER BY with outer LIMIT keeps both: wrap by making the inner the body of a
//!      `SetOp`-free passthrough: bind the inner query, then apply the outer ORDER BY by output
//!      column; if the inner already has order/limit and the outer has its own, nest through a
//!      subquery `RangeKind::Subquery` of a synthetic SELECT * — see PG which does the same via
//!      `transformSelectStmt` on a sub-select).
//!    * `Table(t)` (`TABLE name`) -> equivalent to `SELECT * FROM name`.
//!    * `Insert/Update/Delete/Merge` as a query body only occur inside CTEs (handled by `cte`); here
//!      -> 0A000/42601.
//! 4. ORDER BY on VALUES/set-operation bodies: `order::bind_order_by_output`.
//! 5. `LIMIT`/`OFFSET`/`FETCH`: `order::bind_limit_clause` (also decides `limit_with_ties`; `WITH TIES`
//!    requires ORDER BY: 42601 `WITH TIES cannot be specified without ORDER BY clause`).
//! 6. Locking: `FOR UPDATE|NO KEY UPDATE|SHARE|KEY SHARE [OF t,..] [NOWAIT|SKIP LOCKED]` ->
//!    `LockingClause`; errors 0A000 `FOR UPDATE is not allowed with DISTINCT clause` / `GROUP BY` /
//!    `HAVING` / `aggregate functions` / `window functions` / `set-returning functions in the target
//!    list` / `UNION/INTERSECT/EXCEPT` / `VALUES`? (`diag::locking_not_allowed`), `relation "x" in FOR
//!    UPDATE clause not found in FROM clause` (42P01, `diag::locking_relation_missing`).
//! 7. Pop the CTE frame; compute `BoundQuery.output`; `b.leave(QUERY_FRAME)`.
//!
//! ## Select block ([`bind_select_block`])
//! Order of work (matches `transformSelectStmt`, which fixes error precedence):
//! 1. Push `QueryScope::new(ScopeKind::Select)` onto `b.scopes`.
//! 2. FROM: `from::bind_from_clause` (builds range table, namespace, join tree).
//! 3. Follow PG's `transformSelectStmt` order exactly (it fixes which error wins when several apply):
//!    FROM (`WINDOW` definitions via `window::bind_window_clause` right after it) -> target list -> WHERE
//!    (`expr::bind_boolean(.., ExprCtx::where_(), "WHERE")`) -> HAVING
//!    (`ExprCtx::having()`, "HAVING") -> `order::bind_order_by` -> `group::bind_group_by` ->
//!    `order::bind_distinct` -> `group::resolve_pending_groupings` -> `group::check_grouping` (the 42803
//!    ungrouped-column check over target list, HAVING and ORDER BY expressions) -> unknown-type
//!    resolution of output entries (`coerce::resolve_unknown_output`, only for non-junk entries and
//!    only when `!qctx.keep_unknown_outputs`; `bind_select_block` therefore takes the flag).
//! 4. `SELECT ... INTO` is handled by [`bind_query_statement`], not here.
//! 5. Unsupported select-level syntax (all 42601 or 0A000 with the clause named): `TOP`,
//!    `PREWHERE`, `CONNECT BY`, `QUALIFY`, `CLUSTER BY`, `DISTRIBUTE BY`, `SORT BY`, `LATERAL VIEW`,
//!    `EXCLUDE`, `SELECT AS STRUCT`, optimizer hints, `select_modifiers`.
//! 6. Pop the scope into `BoundSelect { range_table, from, where_, target_list, group_by, having,
//!    distinct, windows, has_aggs, has_windows, has_target_srfs, has_sublinks }` and return it with
//!    the sort keys and `OutputColumn`s (name/type/origin of non-junk targets).
//!
//! ## Statement level
//! [`bind_query_statement`] wraps `bind_query` in `BoundStatement::Query`, and turns
//! `SELECT ... INTO [TEMP] t` into `BoundStatement::CreateTableAs` via
//! `ddl_table::bind_select_into` (TEMP: 0A000).
use crate::source::SourceMap;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    Ident, LimitClause, LockClause, ObjectName, ObjectNamePart, OrderByExpr, OrderByKind, Query, Select, SetExpr,
    Spanned, Table, TableFactor, TableWithJoins,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use super::context::{Binder, QUERY_FRAME};
use super::scope::{QueryScope, ScopeKind};
use super::{cte, ddl_table, from, order, scope, setop, target, values};
use crate::diag;
use crate::ir::{BoundExpr, BoundQuery, BoundSelect, BoundStatement, OutputColumn, QueryBody, SortKey, TargetEntry};

#[path = "select_lock.rs"]
mod select_lock;
pub(super) use select_lock::refuse_locks_in_set_operation;
use select_lock::{
    bind_locking, bind_select_in_scope, dml_in_query_body, drop_made_up_aliases, lock_entries, LockSite,
    reject_query_clauses, reject_ties_with_skip_locked,
};

/// Options for [`bind_query`].
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct QueryCtx {
    /// Column alias list applied to the output names (`WITH x(a,b) AS (..)`, `(select ..) s(a,b)`,
    /// `CREATE VIEW v(a,b) AS`): more aliases than columns -> 42P10 (INVALID_COLUMN_REFERENCE) `WITH query "x" has N
    /// columns available but M columns specified` (`diag::too_many_column_aliases`).
    pub column_aliases: Vec<String>,
    /// The outermost statement query (data-modifying CTEs allowed).
    pub top_level: bool,
    /// Leave `unknown`-typed output columns (bare string literals / NULL / parameters) unresolved
    /// instead of coercing them to `text`; the caller coerces them to a known target type
    /// (INSERT ... SELECT, `UPDATE .. SET (a,b) = (SELECT ..)`). Normal queries: false.
    pub keep_unknown_outputs: bool,
}

/// Result of [`bind_select_block`].
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SelectBlock {
    pub select: BoundSelect,
    pub order_by: Vec<SortKey>,
    pub output: Vec<OutputColumn>,
    /// Aliases of joins, which a locking clause can name but not lock.
    pub join_aliases: Vec<String>,
}

/// Bind a complete query expression (module docs).
pub fn bind_query(b: &mut Binder, q: &Query, qctx: &QueryCtx) -> Result<BoundQuery> {
    bind_query_framed(b, q, qctx, QUERY_FRAME)
}

/// Bind a query that is only the content of a pair of parentheses, which PG's grammar drops.
pub(super) fn bind_query_in_parens(b: &mut Binder, q: &Query, qctx: &QueryCtx) -> Result<BoundQuery> {
    bind_query_framed(b, q, qctx, 0)
}

fn bind_query_framed(b: &mut Binder, q: &Query, qctx: &QueryCtx, frame: u32) -> Result<BoundQuery> {
    if let Err(e) = b.enter(frame) {
        b.leave(frame);
        return Err(e);
    }
    let cte_base = b.cte_frames.len();
    let scope_base = b.scopes.len();
    let result = bind_query_levels(b, q, qctx, cte_base);
    b.cte_frames.truncate(cte_base);
    b.scopes.truncate(scope_base);
    b.leave(frame);
    result
}

/// Bind one simple SELECT block together with the ORDER BY that belongs to it (module docs).
/// `locks`: the locking clauses of the query, which this only looks at for an error PG finds before its own.
pub fn bind_select_block(
    b: &mut Binder,
    sel: &Select,
    order_by: &[OrderByExpr],
    keep_unknown_outputs: bool,
    locks: &[LockClause],
) -> Result<SelectBlock> {
    with_scope(b, ScopeKind::Select, |b| bind_select_in_scope(b, sel, order_by, keep_unknown_outputs, locks))
}

/// `INTO` clause of the leftmost SELECT leaf of a query body (PG `transformSelectStmt` / gram.y: the
/// statement-level `SELECT ... INTO` of a set operation sits on its first SELECT). `None` when the
/// leftmost leaf has no `INTO`, including parenthesized leftmost operands.
pub(super) fn leftmost_select_into(body: &SetExpr) -> Option<&sqlparser::ast::SelectInto> {
    let mut cur = body;
    loop {
        match cur {
            SetExpr::Select(sel) => return sel.into.as_ref(),
            SetExpr::SetOperation { left, .. } => cur = &**left,
            _ => return None,
        }
    }
}

/// Top-level `Statement::Query`: query or `SELECT INTO` (also `SELECT INTO ... UNION SELECT ...`).
pub fn bind_query_statement(b: &mut Binder, q: &Query) -> Result<BoundStatement> {
    if let SetExpr::Merge(_) = &*q.body {
        // `WITH ... MERGE` (PG `transformMergeStmt`): WITH RECURSIVE is rejected.
        if q.with.as_ref().is_some_and(|w| w.recursive) {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "WITH RECURSIVE is not supported for MERGE statement"));
        }
    }
    if let SetExpr::Insert(st) | SetExpr::Update(st) | SetExpr::Delete(st) | SetExpr::Merge(st) = &*q.body {
        return bind_with_dml(b, q, st);
    }
    if let Some(into) = leftmost_select_into(&q.body) {
        return ddl_table::bind_select_into(b, q, into);
    }
    let ctx = QueryCtx { column_aliases: Vec::new(), top_level: true, keep_unknown_outputs: false };
    let bq = bind_query(b, q, &ctx)?;
    Ok(BoundStatement::Query(Box::new(bq)))
}

/// `WITH ... INSERT/UPDATE/DELETE`: the WITH list is bound at the top level (PG `transformWithClause`
/// on the DML statement), then the DML statement with the CTE frame visible; the CTEs go to the
/// statement's `ctes`.
fn bind_with_dml(b: &mut Binder, q: &Query, st: &sqlparser::ast::Statement) -> Result<BoundStatement> {
    if let Err(e) = b.enter(QUERY_FRAME) {
        b.leave(QUERY_FRAME);
        return Err(e);
    }
    let cte_base = b.cte_frames.len();
    let scope_base = b.scopes.len();
    let result = bind_with_dml_levels(b, q, st, cte_base);
    b.cte_frames.truncate(cte_base);
    b.scopes.truncate(scope_base);
    b.leave(QUERY_FRAME);
    result
}

fn bind_with_dml_levels(b: &mut Binder, q: &Query, st: &sqlparser::ast::Statement, cte_base: usize) -> Result<BoundStatement> {
    let with = q.with.as_ref().ok_or_else(|| PgError::internal("binder: data-modifying query body without WITH"))?;
    let mut ctes = cte::bind_with(b, with, true)?;
    let mut bound = super::dispatch::bind_inner_statement(b, st, false)?;
    if let Some(frame) = b.cte_frames.get(cte_base) {
        for entry in &frame.entries {
            if let Some(c) = ctes.get_mut(entry.index as usize) {
                c.ref_count = entry.ref_count;
            }
        }
    }
    match &mut bound {
        BoundStatement::Insert(x) => x.ctes = ctes,
        BoundStatement::Update(x) => x.ctes = ctes,
        BoundStatement::Delete(x) => x.ctes = ctes,
        BoundStatement::Merge(x) => x.ctes = ctes,
        _ => return Err(PgError::internal("binder: WITH on a statement that is not INSERT/UPDATE/DELETE")),
    }
    Ok(bound)
}

/// Bind a query that is used as a sub-select source (derived table, view body, CTE body) with
/// optional column aliases; thin wrapper over [`bind_query`] that sets `top_level = false`.
pub fn bind_subselect(b: &mut Binder, q: &Query, column_aliases: &[String]) -> Result<BoundQuery> {
    let ctx = QueryCtx { column_aliases: column_aliases.to_vec(), top_level: false, keep_unknown_outputs: false };
    bind_query(b, q, &ctx)
}

// ---------------------------------------------------------------------------------------------
// Query levels (WITH, body, tail, locking)
// ---------------------------------------------------------------------------------------------

/// Runs `f` with a fresh query scope pushed; the scope stack is restored on every path.
pub(super) fn with_scope<T>(b: &mut Binder, kind: ScopeKind, f: impl FnOnce(&mut Binder) -> Result<T>) -> Result<T> {
    let base = b.scopes.len();
    b.scopes.push(QueryScope::new(kind));
    let out = f(b);
    b.scopes.truncate(base);
    out
}

fn bind_query_levels(b: &mut Binder, q: &Query, qctx: &QueryCtx, cte_base: usize) -> Result<BoundQuery> {
    reject_query_clauses(q)?;
    reject_ties_with_skip_locked(b, q)?;
    if matches!(&*q.body, SetExpr::SetOperation { .. }) {
        refuse_locks_in_set_operation(b.table_layout.as_ref(), &q.locks)?;
    }
    // The parser's placeholder WITH list on a parenthesized query is not a WITH clause.
    let with = q.with.as_ref().filter(|w| {
        !w.cte_tables
            .iter()
            .any(|cte| b.syntax_marker(cte.alias.name.span) == Some(&crate::table_layout::SyntaxMarker::ParenthesizedQuery))
    });
    let mut ctes = match with {
        Some(with) => cte::bind_with(b, with, qctx.top_level)?,
        None => Vec::new(),
    };
    let order_items = order_by_items(q)?;
    let mut bq = match &*q.body {
        SetExpr::Query(inner) => bind_parenthesized(b, q, inner, qctx)?,
        _ => bind_plain_body(b, q, qctx, order_items)?,
    };
    if with.is_some() {
        // The frame pushed by `bind_with` is still present here (the caller truncates it).
        if let Some(frame) = b.cte_frames.get(cte_base) {
            for entry in &frame.entries {
                if let Some(bound) = ctes.get_mut(entry.index as usize) {
                    bound.ref_count = entry.ref_count;
                }
            }
        }
        bq.ctes = ctes;
    }
    apply_output_aliases(&mut bq.output, &qctx.column_aliases)?;
    Ok(bq)
}

/// A parenthesized query used as the whole body: its ORDER BY / LIMIT / OFFSET / FETCH / locking
/// clauses of the outer level are merged into it (PG `insertSelectOptions`), so no synthetic
/// wrapper level is needed.
fn bind_parenthesized(b: &mut Binder, q: &Query, inner: &Query, qctx: &QueryCtx) -> Result<BoundQuery> {
    if q.with.is_some() && inner.with.is_some() {
        return Err(diag::syntax("multiple WITH clauses not allowed", None));
    }
    let child = QueryCtx {
        column_aliases: Vec::new(),
        top_level: qctx.top_level,
        keep_unknown_outputs: qctx.keep_unknown_outputs,
    };
    let outer_tail = q.order_by.is_some() || q.limit_clause.is_some() || q.fetch.is_some() || !q.locks.is_empty();
    if !outer_tail {
        return bind_query_in_parens(b, inner, &child);
    }
    let merged = merge_parenthesized(q, inner)?;
    bind_query_in_parens(b, &merged, &child)
}

fn merge_parenthesized(outer: &Query, inner: &Query) -> Result<Query> {
    let mut merged = inner.clone();
    if let Some(ob) = outer.order_by.as_ref() {
        if inner.order_by.is_some() {
            return Err(diag::syntax("multiple ORDER BY clauses not allowed", None));
        }
        merged.order_by = Some(ob.clone());
    }
    merged.limit_clause = merge_limit(outer.limit_clause.as_ref(), inner.limit_clause.as_ref())?;
    if let Some(fetch) = outer.fetch.as_ref() {
        if inner.fetch.is_some() {
            return Err(diag::syntax("multiple LIMIT clauses not allowed", None));
        }
        merged.fetch = Some(fetch.clone());
    }
    if !outer.locks.is_empty() {
        merged.locks.extend(outer.locks.iter().cloned());
    }
    Ok(merged)
}

fn merge_limit(outer: Option<&LimitClause>, inner: Option<&LimitClause>) -> Result<Option<LimitClause>> {
    match (outer, inner) {
        (None, None) => Ok(None),
        (Some(o), None) => Ok(Some(o.clone())),
        (None, Some(i)) => Ok(Some(i.clone())),
        (
            Some(LimitClause::LimitOffset { limit: ol, offset: oo, limit_by: olb }),
            Some(LimitClause::LimitOffset { limit: il, offset: io, limit_by: ilb }),
        ) => {
            if !olb.is_empty() || !ilb.is_empty() {
                return Err(diag::syntax_error_near("BY", None));
            }
            if ol.is_some() && il.is_some() {
                return Err(diag::syntax("multiple LIMIT clauses not allowed", None));
            }
            if oo.is_some() && io.is_some() {
                return Err(diag::syntax("multiple OFFSET clauses not allowed", None));
            }
            Ok(Some(LimitClause::LimitOffset {
                limit: ol.clone().or_else(|| il.clone()),
                offset: oo.clone().or_else(|| io.clone()),
                limit_by: Vec::new(),
            }))
        }
        _ => Err(diag::syntax_error_near(",", None)),
    }
}

/// Body of a query that is not a parenthesized query: SELECT block, VALUES, set operation or TABLE.
fn bind_plain_body(b: &mut Binder, q: &Query, qctx: &QueryCtx, order_items: &[OrderByExpr]) -> Result<BoundQuery> {
    match &*q.body {
        SetExpr::Select(sel) => {
            let block = bind_select_block(b, sel, order_items, qctx.keep_unknown_outputs, &q.locks)?;
            let (limit, offset, with_ties, limit_all) = bind_tail(b, q, !block.order_by.is_empty())?;
            let locking = bind_locking(b, &q.locks, LockSite::Select(&block.select, &block.join_aliases))?;
            let mut block = block;
            lock_entries(b, &mut block.select, &locking)?;
            // Only now: a locking clause names the alias as the text has it.
            drop_made_up_aliases(b, &mut block.select.range_table);
            Ok(BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Select(Box::new(block.select)),
                output: block.output,
                order_by: block.order_by,
                limit,
                offset,
                limit_with_ties: with_ties, limit_all,
                locking,
            })
        }
        SetExpr::Values(v) => {
            let bv = with_scope(b, ScopeKind::Empty, |b| values::bind_values_body(b, v, None))?;
            let output = values::values_output_columns(&bv, &[]);
            let order_by = order::bind_order_by_output(b, order_items, &output, &[])?;
            let (limit, offset, with_ties, limit_all) = bind_tail(b, q, !order_by.is_empty())?;
            let locking = bind_locking(b, &q.locks, LockSite::Values)?;
            Ok(BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Values(bv),
                output,
                order_by,
                limit,
                offset,
                limit_with_ties: with_ties, limit_all,
                locking,
            })
        }
        SetExpr::SetOperation { op, set_quantifier, left, right } => {
            let child = QueryCtx { column_aliases: Vec::new(), top_level: false, keep_unknown_outputs: qctx.keep_unknown_outputs };
            let setop_bq = setop::bind_set_operation(b, op, set_quantifier, left, right, &child)?;
            let BoundQuery { body, output, .. } = setop_bq;
            order::check_setop_order_qualifiers(b, order_items)?;
            let leaves = setop_leaf_outputs(&body);
            let order_by = order::bind_order_by_output(b, order_items, &output, &leaves)?;
            order::check_setop_sort_collations(b, &body, &order_by)?;
            let (limit, offset, with_ties, limit_all) = bind_tail(b, q, !order_by.is_empty())?;
            let locking = bind_locking(b, &q.locks, LockSite::SetOp)?;
            Ok(BoundQuery { ctes: Vec::new(), body, output, order_by, limit, offset, limit_with_ties: with_ties, limit_all, locking })
        }
        SetExpr::Table(t) => {
            let (body, output) = bind_table_body(b, t)?;
            let order_by = order::bind_order_by_output(b, order_items, &output, &[])?;
            let (limit, offset, with_ties, limit_all) = bind_tail(b, q, !order_by.is_empty())?;
            let site = match &body {
                QueryBody::Select(s) => LockSite::Select(s, &[]),
                _ => LockSite::SetOp,
            };
            let locking = bind_locking(b, &q.locks, site)?;
            let mut body = body;
            if let QueryBody::Select(s) = &mut body {
                lock_entries(b, s, &locking)?;
            }
            Ok(BoundQuery { ctes: Vec::new(), body, output, order_by, limit, offset, limit_with_ties: with_ties, limit_all, locking })
        }
        SetExpr::Query(_) => Err(PgError::internal("binder: parenthesized query reached the plain query body")),
        SetExpr::Insert(s) => Err(dml_in_query_body(b, s, "INSERT")),
        SetExpr::Update(s) => Err(dml_in_query_body(b, s, "UPDATE")),
        SetExpr::Delete(s) => Err(dml_in_query_body(b, s, "DELETE")),
        SetExpr::Merge(_) => Err(diag::syntax_error_near("MERGE", None)),
    }
}

/// `LIMIT` / `OFFSET` / `FETCH`, bound without any column namespace.
fn bind_tail(b: &mut Binder, q: &Query, has_order: bool) -> Result<(Option<BoundExpr>, Option<BoundExpr>, bool, bool)> {
    let (limit, offset, with_ties) =
        with_scope(b, ScopeKind::Empty, |b| order::bind_limit_clause(b, q.limit_clause.as_ref(), q.fetch.as_ref()))?;
    if with_ties && !has_order {
        return Err(diag::syntax(
            "WITH TIES cannot be specified without ORDER BY clause",
            fetch_with_ties_position(b, q),
        ));
    }
    // `LIMIT ALL` and `LIMIT NULL` bind to no count, but the clause was written.
    // A `FETCH FIRST NULL ROWS` binds to no count too (PG keeps the NULL as well).
    let written = match (&q.fetch, &q.limit_clause) {
        (Some(fetch), _) => fetch.quantity.is_some(),
        (None, Some(LimitClause::LimitOffset { limit: Some(_), .. })) => true,
        (None, _) => limit_all_written(b.src, q),
    };
    let limit_all = limit.is_none() && written;
    Ok((limit, offset, with_ties, limit_all))
}

/// Whether the tail of `q` has a top-level `LIMIT ALL` or `LIMIT NULL`. sqlparser drops a bare `LIMIT ALL`
/// from the tree, so the source tokens after the body decide it (as [`fetch_with_ties_position`] does).
pub(super) fn limit_all_written(src: &SourceMap, q: &Query) -> bool {
    if !src.text().as_bytes().windows(5).any(|w| w.eq_ignore_ascii_case(b"limit")) {
        return false;
    }
    let Some(start) = src.pos_of_span(q.body.span()) else { return false };
    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, src.text()).tokenize_with_location() else { return false };
    let tokens: Vec<_> = tokens
        .iter()
        .skip_while(|t| src.char_pos(t.span.start).is_some_and(|pos| pos < start))
        .take_while(|t| t.token != Token::SemiColon)
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect();
    let word_is = |token: &Token, keyword: &str| {
        matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(keyword))
    };
    let mut depth = 0usize;
    for window in tokens.windows(2) {
        let [limit, count] = window else { continue };
        match limit.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && word_is(&limit.token, "LIMIT") && (word_is(&count.token, "ALL") || word_is(&count.token, "NULL")) {
            return true;
        }
    }
    false
}

/// PostgreSQL's insertSelectOptions reports the WITH token. sqlparser's Fetch span
/// only covers the optional count, so recover the clause from the source tokens.
fn fetch_with_ties_position(b: &Binder, q: &Query) -> Option<u32> {
    let fetch = q.fetch.as_ref()?;
    let start = b.pos(q.body.as_ref()).or_else(|| b.pos(fetch))?;
    let tail = b.src.char_pos(fetch.span().end).or_else(|| b.src.char_pos(q.body.span().end))?;
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, b.src.text()).tokenize_with_location().ok()?;
    let tokens: Vec<_> = tokens
        .iter()
        .skip_while(|t| b.src.char_pos(t.span.start).is_some_and(|pos| pos < start))
        .take_while(|t| t.token != Token::SemiColon)
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .collect();
    let word_is = |token: &Token, keyword: &str| {
        matches!(token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(keyword))
    };
    let mut depth = 0usize;
    for window in tokens.windows(3) {
        let [row, with, ties] = window else { continue };
        match row.token {
            Token::LParen => depth += 1,
            // A query tail can have been merged from outside the body's parentheses.
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0
            && (word_is(&row.token, "ROW") || word_is(&row.token, "ROWS"))
            && word_is(&with.token, "WITH")
            && word_is(&ties.token, "TIES")
        {
            let pos = b.src.char_pos(with.span.start)?;
            if pos >= tail {
                return Some(pos);
            }
        }
    }
    None
}

/// `TABLE name` (and `TABLE schema.name`): the same as `SELECT * FROM name`.
fn bind_table_body(b: &mut Binder, t: &Table) -> Result<(QueryBody, Vec<OutputColumn>)> {
    let name = match t.table_name.as_ref() {
        Some(n) => n.clone(),
        None => return Err(diag::syntax_error_near("TABLE", None)),
    };
    let mut parts: Vec<ObjectNamePart> = Vec::with_capacity(2);
    if let Some(schema) = t.schema_name.as_ref() {
        parts.push(ObjectNamePart::Identifier(Ident::new(schema.clone())));
    }
    parts.push(ObjectNamePart::Identifier(Ident::new(name)));
    let twj = TableWithJoins {
        relation: TableFactor::Table {
            name: ObjectName(parts),
            alias: None,
            args: None,
            with_hints: Vec::new(),
            version: None,
            with_ordinality: false,
            partitions: Vec::new(),
            json_path: None,
            sample: None,
            index_hints: Vec::new(),
        },
        joins: Vec::new(),
    };
    with_scope(b, ScopeKind::Select, |b| {
        let from_items = from::bind_from_clause(b, std::slice::from_ref(&twj))?;
        let stars = scope::expand_star(b, None, None)?;
        let mut target_list: Vec<TargetEntry> = Vec::with_capacity(stars.len());
        for (col_name, expr) in stars {
            let origin = target::origin_of(b, &expr)?;
            target_list.push(TargetEntry { expr, name: col_name, junk: false, origin });
        }
        let output: Vec<OutputColumn> = target_list
            .iter()
            .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: t.origin })
            .collect();
        let range_table = std::mem::take(&mut b.scope_mut()?.range_table);
        let select = BoundSelect { range_table, from: from_items, target_list, ..BoundSelect::empty() };
        Ok((QueryBody::Select(Box::new(select)), output))
    })
}

/// Output column aliases (`WITH x(a, b) AS (...)`): renames the leading columns.
fn apply_output_aliases(output: &mut [OutputColumn], aliases: &[String]) -> Result<()> {
    if aliases.is_empty() {
        return Ok(());
    }
    if aliases.len() > output.len() {
        return Err(PgError::new(
            SqlState::INVALID_COLUMN_REFERENCE,
            format!("WITH query has {} columns available but {} columns specified", output.len(), aliases.len()),
        ));
    }
    for (col, name) in output.iter_mut().zip(aliases.iter()) {
        col.name = name.clone();
    }
    Ok(())
}

/// The query-level ORDER BY items (`ORDER BY ALL` is not PostgreSQL syntax).
/// Output columns of each leaf of a set-operation tree, left to right (PG's `*SELECT* N` entries).
fn setop_leaf_outputs(body: &QueryBody) -> Vec<&[OutputColumn]> {
    let mut leaves = Vec::new();
    collect_setop_leaves(body, &mut leaves);
    leaves
}

fn collect_setop_leaves<'a>(body: &'a QueryBody, leaves: &mut Vec<&'a [OutputColumn]>) {
    if let QueryBody::SetOp(set) = body {
        for child in [&set.left, &set.right] {
            match &child.body {
                QueryBody::SetOp(_) => collect_setop_leaves(&child.body, leaves),
                _ => leaves.push(&child.output),
            }
        }
    }
}

fn order_by_items(q: &Query) -> Result<&[OrderByExpr]> {
    match q.order_by.as_ref() {
        None => {
            let empty: &[OrderByExpr] = &[];
            Ok(empty)
        }
        Some(ob) => match &ob.kind {
            OrderByKind::Expressions(items) => Ok(items.as_slice()),
            OrderByKind::All(_) => Err(diag::syntax_error_near("ALL", None)),
        },
    }
}
