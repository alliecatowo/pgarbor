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
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    Distinct, Ident, LimitClause, LockClause, NonBlock, ObjectName, ObjectNamePart, OrderByExpr, OrderByKind, Query,
    Select, SelectFlavor, SetExpr, Spanned, Table, TableFactor, TableWithJoins,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

use super::context::{Binder, BoundArg, ExprCtx, QUERY_FRAME};
use super::scope::{QueryScope, ScopeKind};
use super::{coerce, cte, ddl_table, expr, from, group, order, scope, setop, target, values, window, virtual_wrap};
use crate::diag;
use crate::locking;
use crate::ir::{
    BoundExpr, BoundQuery, BoundSelect, BoundStatement, DistinctSpec, ExprKind, GroupBy, LockWait, LockingClause,
    OutputColumn, QueryBody, RangeEntry, RangeKind, SortKey, TargetEntry, XmlOp,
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
        refuse_locks_in_set_operation(&q.locks)?;
    }
    // The parser's placeholder WITH list on a parenthesized query is not a WITH clause.
    let with = q.with.as_ref().filter(|w| {
        !w.cte_tables.iter().any(|cte| cte.alias.name.value == crate::parser::PARENTHESIZED_QUERY_MARKER)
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
            let setop_bq = setop::bind_set_operation(b, op, set_quantifier, &**left, &**right, &child)?;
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
                QueryBody::Select(s) => LockSite::Select(&**s, &[]),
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

/// Non-PostgreSQL query clauses: syntax errors naming the keyword (42601).
fn reject_query_clauses(q: &Query) -> Result<()> {
    if q.for_clause.is_some() {
        return Err(diag::syntax_error_near("FOR", None));
    }
    if q.settings.is_some() {
        return Err(diag::syntax_error_near("SETTINGS", None));
    }
    if q.format_clause.is_some() {
        return Err(diag::syntax_error_near("FORMAT", None));
    }
    if !q.pipe_operators.is_empty() {
        return Err(diag::syntax_error_near("|>", None));
    }
    if let Some(lc) = q.limit_clause.as_ref() {
        match lc {
            LimitClause::LimitOffset { limit, limit_by, .. } => {
                if !limit_by.is_empty() {
                    return Err(diag::syntax_error_near("BY", None));
                }
                if limit.is_some() && q.fetch.is_some() {
                    return Err(diag::syntax_error_near("FETCH", None));
                }
            }
            LimitClause::OffsetCommaLimit { .. } => return Err(diag::syntax_error_near(",", None)),
        }
    }
    if let Some(ob) = q.order_by.as_ref() {
        if ob.interpolate.is_some() {
            return Err(diag::syntax_error_near("INTERPOLATE", None));
        }
        match &ob.kind {
            OrderByKind::All(_) => return Err(diag::syntax_error_near("ALL", None)),
            OrderByKind::Expressions(items) => {
                if items.iter().any(|item| item.with_fill.is_some()) {
                    return Err(diag::syntax_error_near("WITH", None));
                }
            }
        }
    }
    Ok(())
}

/// PG gram.y `insertSelectOptions`: `WITH TIES` cannot be combined with a `SKIP LOCKED` locking clause
/// (42601 at the `WITH` token, `limitClause->optionLoc`). The parser raises it before anything is bound.
/// Without ORDER BY the parser reports the missing ORDER BY first, so that case is left to `bind_tail`.
fn reject_ties_with_skip_locked(b: &Binder, q: &Query) -> Result<()> {
    let with_ties = q.fetch.as_ref().is_some_and(|f| f.with_ties);
    if !with_ties || !q.locks.iter().any(|l| matches!(l.nonblock, Some(NonBlock::SkipLocked))) {
        return Ok(());
    }
    let items = order_by_items(q)?;
    let anchor = match q.fetch.as_ref().and_then(|f| f.quantity.as_ref()).or_else(|| items.last().map(|i| &i.expr)) {
        Some(e) if !items.is_empty() => e,
        _ => return Ok(()),
    };
    let start = match b.src.byte_offset(anchor.span().end) {
        Some(s) => s,
        None => return Ok(()),
    };
    match find_with_ties_keyword(b.src.text(), start) {
        Some(at) => Err(diag::syntax("SKIP LOCKED and WITH TIES options cannot be used together", Some(b.src.pos_of_byte(at)))),
        None => Ok(()),
    }
}

/// Byte index of the first `WITH` word at or after `start` that is followed by `TIES` (a whole word,
/// ASCII case-insensitive). Used to locate the `WITH` token that follows the ORDER BY / FETCH text.
fn find_with_ties_keyword(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = start;
    while i + 4 <= bytes.len() {
        let whole = i == 0 || !is_word(bytes[i - 1]);
        if whole && bytes[i..i + 4].eq_ignore_ascii_case(b"WITH") && bytes.get(i + 4).is_some_and(|c| c.is_ascii_whitespace()) {
            let rest = text.get(i + 4..).unwrap_or("").trim_start();
            if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"TIES") && rest.as_bytes().get(4).map_or(true, |&c| !is_word(c)) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// SELECT-level syntax that PostgreSQL does not have (42601), or that is not supported (0A000).
fn reject_select_extensions(b: &Binder, sel: &Select) -> Result<()> {
    if let Some(into) = &sel.into {
        // PG reports this at the INTO target name (gram.y `into_clause` location).
        let pos = into.targets.first().and_then(|t| b.pos(t));
        return Err(diag::syntax("SELECT ... INTO is not allowed here", pos));
    }
    if sel.top.is_some() {
        return Err(diag::syntax_error_near("TOP", None));
    }
    if sel.prewhere.is_some() {
        return Err(diag::syntax_error_near("PREWHERE", None));
    }
    if !sel.connect_by.is_empty() {
        return Err(diag::syntax_error_near("CONNECT", None));
    }
    if sel.qualify.is_some() {
        return Err(diag::syntax_error_near("QUALIFY", None));
    }
    if !sel.cluster_by.is_empty() {
        return Err(diag::syntax_error_near("CLUSTER", None));
    }
    if !sel.distribute_by.is_empty() {
        return Err(diag::syntax_error_near("DISTRIBUTE", None));
    }
    if !sel.sort_by.is_empty() {
        return Err(diag::syntax_error_near("SORT", None));
    }
    if !sel.lateral_views.is_empty() {
        return Err(diag::syntax_error_near("LATERAL", None));
    }
    if sel.exclude.is_some() {
        return Err(diag::syntax_error_near("EXCLUDE", None));
    }
    if sel.value_table_mode.is_some() {
        return Err(diag::syntax_error_near("AS", None));
    }
    if !matches!(sel.flavor, SelectFlavor::Standard) {
        return Err(diag::syntax_error_near("FROM", None));
    }
    if sel.select_modifiers.is_some() {
        return Err(diag::syntax_error_near("SELECT", None));
    }
    if !sel.optimizer_hints.is_empty() {
        return Err(diag::unsupported_construct("optimizer hints", None));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// SELECT block (PG transformSelectStmt order)
// ---------------------------------------------------------------------------------------------

fn bind_select_in_scope(
    b: &mut Binder,
    sel: &Select,
    order_items: &[OrderByExpr],
    keep_unknown_outputs: bool,
    locks: &[LockClause],
) -> Result<SelectBlock> {
    reject_select_extensions(b, sel)?;
    virtual_wrap::begin_select(b, sel)?;
    let from_items = from::bind_from_clause(b, &sel.from)?;
    // Named WINDOW definitions are bound after FROM (their PARTITION BY / ORDER BY reference its
    // columns) and before the target list, so that `OVER w` can refer to them.
    if !sel.named_window.is_empty() {
        window::bind_window_clause(b, &sel.named_window)?;
    }
    b.scope_mut()?.aggs_allowed_here = true;
    // Defer resolving unknown output expressions until after WHERE/HAVING/ORDER BY/GROUP BY so
    // parameter types are deduced consistently (PG 18.7 raises 42P08 on `SELECT $1 WHERE $1 > 0`).
    let mut target_list = target::bind_target_list(b, &sel.projection, ExprCtx::select_list(), true)?;
    let where_ = match sel.selection.as_ref() {
        Some(e) => Some(expr::bind_boolean(b, e, ExprCtx::where_(), "WHERE")?),
        None => None,
    };
    let mut having = match sel.having.as_ref() {
        Some(e) => Some(expr::bind_boolean(b, e, ExprCtx::having(), "HAVING")?),
        None => None,
    };
    // PostgreSQL transforms ORDER BY before GROUP BY, so sort-expression errors win
    // and grouping can reuse target entries added for sorting.
    let distinct_hint = if matches!(sel.distinct, Some(Distinct::Distinct)) { DistinctSpec::All } else { DistinctSpec::None };
    let sort_keys = order::bind_order_by(b, order_items, &mut target_list, &distinct_hint)?;
    let group_by = group::bind_group_by(b, &sel.group_by, &mut target_list)?;
    let distinct = order::bind_distinct(b, sel.distinct.as_ref(), &sel.projection, &mut target_list, &sort_keys)?;
    b.scope_mut()?.aggs_allowed_here = false;
    let mut windows = std::mem::take(&mut b.scope_mut()?.windows);
    group::resolve_pending_groupings(b, &group_by, &mut target_list, having.as_mut(), &mut windows)?;
    let has_aggs = b.scope()?.has_aggs;
    if let Err(e) = group::check_grouping(b, &group_by, &target_list, having.as_ref(), &windows, has_aggs) {
        // PG checks the locking clauses of the query before its aggregates.
        if let Some(lock) = locks.first() {
            let clause = locking::decode(lock)?.0.clause();
            check_lockable(&distinct, &group_by, having.is_some(), has_aggs, false, false, clause)?;
        }
        return Err(e);
    }
    if !keep_unknown_outputs {
        for entry in target_list.iter_mut() {
            if !entry.junk && entry.expr.ty.oid == pgarbor_types::oids::UNKNOWN {
                let arg = BoundArg::new(entry.expr.clone(), None);
                entry.expr = coerce::resolve_unknown_output(b, &arg)?;
            }
        }
    }
    let output: Vec<OutputColumn> = target_list
        .iter()
        .filter(|t| !t.junk)
        .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: t.origin })
        .collect();
    let expansions = virtual_wrap::wrap_marked(b)?;
    let sc = b.scope_mut()?;
    let joins = sc.namespace.iter().filter(|item| item.rel_visible && item.rt_index.is_none() && item.view.is_none());
    let join_aliases = joins.filter_map(|item| item.alias.clone()).collect();
    let range_table = std::mem::take(&mut sc.range_table);
    let mut select = BoundSelect {
        range_table,
        from: from_items,
        where_,
        target_list,
        group_by,
        having,
        distinct,
        windows,
        has_aggs,
        has_windows: sc.has_windows,
        has_target_srfs: sc.has_target_srfs,
        has_sublinks: sc.has_sublinks,
    };
    virtual_wrap::expand(&mut select, expansions)?;
    Ok(SelectBlock { select, order_by: sort_keys, output, join_aliases })
}

// ---------------------------------------------------------------------------------------------
// Locking clauses
// ---------------------------------------------------------------------------------------------

/// The query body a locking clause is attached to.
enum LockSite<'a> {
    /// With the aliases of its joins.
    Select(&'a BoundSelect, &'a [String]),
    Values,
    SetOp,
}

/// Apply `locking` to the entries of `sel` it names: what a row lock needs of them.
fn lock_entries(b: &mut Binder, sel: &mut BoundSelect, locking: &[LockingClause]) -> Result<()> {
    for (i, entry) in sel.range_table.iter_mut().enumerate() {
        let index = i as u32 + 1;
        if locking.iter().any(|l| l.of.is_empty() || l.of.contains(&index)) {
            super::rls::add_locking_quals(b, entry)?;
            mark_locked(entry);
        }
    }
    Ok(())
}

/// PG's `RTE_TABLEFUNC`: XMLTABLE and JSON_TABLE.
fn is_table_function(e: &BoundExpr) -> bool {
    matches!(e.kind, ExprKind::JsonTable(_)) || matches!(&e.kind, ExprKind::Xml(x) if matches!(x.op, XmlOp::Table { .. }))
}

/// Record that the rows of `entry` are locked, and those of the relations a view or sub-select reads (PG
/// `markQueryForLocking`).
fn mark_locked(entry: &mut RangeEntry) {
    entry.access.lock = true;
    if let RangeKind::Subquery { query } = &mut entry.kind {
        if let QueryBody::Select(sel) = &mut query.body {
            sel.range_table.iter_mut().for_each(mark_locked);
        }
    }
}

/// PG refuses a locking clause on a set operation, or on one of its arms, before it looks at the rest.
pub(super) fn refuse_locks_in_set_operation(locks: &[LockClause]) -> Result<()> {
    let Some(lock) = locks.first() else { return Ok(()) };
    Err(diag::locking_not_allowed(locking::decode(lock)?.0.clause(), "UNION/INTERSECT/EXCEPT", None))
}

fn bind_locking(b: &mut Binder, locks: &[LockClause], site: LockSite<'_>) -> Result<Vec<LockingClause>> {
    let mut out: Vec<LockingClause> = Vec::with_capacity(locks.len());
    for lock in locks {
        let (strength, names) = locking::decode(lock)?;
        let clause = strength.clause();
        match &site {
            LockSite::Values => {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{clause} cannot be applied to VALUES")));
            }
            LockSite::SetOp => return Err(diag::locking_not_allowed(clause, "UNION/INTERSECT/EXCEPT", None)),
            LockSite::Select(s, _) => check_select_lockable(s, clause)?,
        }
        let wait = match lock.nonblock {
            None => LockWait::Block,
            Some(NonBlock::Nowait) => LockWait::NoWait,
            Some(NonBlock::SkipLocked) => LockWait::SkipLocked,
        };
        let mut of: Vec<u32> = Vec::with_capacity(names.len());
        if let LockSite::Select(s, join_aliases) = &site {
            for id in names {
                if locking::is_qualified(id) {
                    let message = format!("{clause} must specify unqualified relation names");
                    return Err(diag::syntax(message, b.pos_span(id.span)));
                }
                let name = b.ident(id);
                let refused = |what: &str| {
                    let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{clause} cannot be applied to {what}"));
                    diag::with_position(e, b.pos_span(id.span))
                };
                match s.range_table.iter().position(|entry| entry.visible && entry.alias == name) {
                    Some(idx) => {
                        match &s.range_table[idx].kind {
                            RangeKind::Function { funcs, .. } => {
                                let table = matches!(funcs.as_slice(), [f] if is_table_function(&f.expr));
                                return Err(refused(if table { "a table function" } else { "a function" }));
                            }
                            RangeKind::Cte { .. } => return Err(refused("a WITH query")),
                            RangeKind::Transition { .. } => return Err(refused("a named tuplestore")),
                            // `(VALUES ...) x` is a sub-select in PostgreSQL.
                            RangeKind::Relation { .. } | RangeKind::Subquery { .. } | RangeKind::Values { .. } | RangeKind::Computed { .. } => {}
                        }
                        of.push(idx as u32 + 1)
                    }
                    None if join_aliases.contains(&name) => return Err(refused("a join")),
                    None => return Err(diag::locking_relation_missing(&name, clause, b.pos_span(id.span))),
                }
            }
        }
        if let LockSite::Select(s, _) = &site {
            check_lockable_relations(&s.range_table, &of)?;
            check_sub_selects_lockable(s, &of, clause, false)?;
        }
        out.push(LockingClause { strength, wait, of });
    }
    Ok(out)
}

/// A level of a stored text is bound: an alias the printer had made up there goes back to the relation's
/// name, for the next print to choose again (`StoredExpr::generated_aliases`).
fn drop_made_up_aliases(b: &Binder, range_table: &mut [RangeEntry]) {
    for entry in range_table {
        if let RangeKind::Relation { name, pseudo: None, .. } = &entry.kind {
            if !entry.written_alias && entry.alias != *name && b.env.stored_alias_is_generated(&entry.alias) {
                entry.alias.clone_from(name);
            } else if entry.written_alias {
                if let Some(written) = b.env.stored_written_alias(&entry.alias) {
                    entry.alias = written;
                }
            }
        }
    }
}

/// PG `CheckValidRowMarkRel`: a relation that is row-locked must not be a materialized view, a
/// TOAST table or a sequence (a materialized view may still be referenced without a lock). `of` holds the 1-based
/// range-table indexes named by `OF`; empty means every relation of the query level is locked.
fn check_lockable_relations(range_table: &[RangeEntry], of: &[u32]) -> Result<()> {
    for (i, entry) in range_table.iter().enumerate() {
        if !of.is_empty() && !of.contains(&(i as u32 + 1)) {
            continue;
        }
        if let RangeKind::Relation { name, rel_kind, .. } = &entry.kind {
            let what = match rel_kind {
                RelKind::MatView => "materialized view",
                RelKind::Sequence => "sequence",
                RelKind::Toast => "TOAST relation",
                _ => continue,
            };
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("cannot lock rows in {what} \"{name}\""),
            ));
        }
    }
    Ok(())
}

/// `FOR UPDATE` and `FOR SHARE` lock the rows of the sub-selects named by `of` (empty: all) too, so what does not go
/// together with a locking clause must not be in them either (PG `transformLockingClause`). A view may contain it as
/// long as no table is next to it (`markQueryForLocking`); `in_view` says that `s` is the query of one.
fn check_sub_selects_lockable(s: &BoundSelect, of: &[u32], clause: &str, in_view: bool) -> Result<()> {
    for (i, entry) in s.range_table.iter().enumerate() {
        let RangeKind::Subquery { query } = &entry.kind else { continue };
        if entry.access.rls_wrapper || !of.is_empty() && !of.contains(&(i as u32 + 1)) {
            continue;
        }
        let in_view = in_view || entry.access.view.is_some();
        match &query.body {
            QueryBody::Select(sub) => {
                let locks_rows = |e: &RangeEntry| matches!(e.kind, RangeKind::Relation { .. } | RangeKind::Subquery { .. });
                if !in_view || sub.range_table.iter().any(locks_rows) {
                    check_select_lockable(sub, clause)?;
                }
                check_lockable_relations(&sub.range_table, &[])?;
                check_sub_selects_lockable(sub, &[], clause, in_view)?;
            }
            QueryBody::SetOp(_) if !in_view => {
                return Err(diag::locking_not_allowed(clause, "UNION/INTERSECT/EXCEPT", None));
            }
            QueryBody::SetOp(_) | QueryBody::Values(_) => {}
        }
    }
    Ok(())
}

/// PG `CheckSelectLocking`: which SELECT features forbid `FOR UPDATE` / `FOR SHARE`.
fn check_select_lockable(s: &BoundSelect, clause: &str) -> Result<()> {
    let (having, srfs) = (s.having.is_some(), s.has_target_srfs);
    check_lockable(&s.distinct, &s.group_by, having, s.has_aggs, s.has_windows, srfs, clause)
}

/// [`check_select_lockable`] for a SELECT that is not complete yet.
fn check_lockable(
    distinct: &DistinctSpec,
    group_by: &GroupBy,
    having: bool,
    has_aggs: bool,
    has_windows: bool,
    has_target_srfs: bool,
    clause: &str,
) -> Result<()> {
    let what = if !matches!(distinct, DistinctSpec::None) {
        "DISTINCT clause"
    } else if !group_by.exprs.is_empty() || group_by.sets.is_some() {
        "GROUP BY clause"
    } else if having {
        "HAVING clause"
    } else if has_aggs {
        "aggregate functions"
    } else if has_windows {
        "window functions"
    } else if has_target_srfs {
        "set-returning functions in the target list"
    } else {
        return Ok(());
    };
    Err(diag::locking_not_allowed(clause, what, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_expr_text;

    fn lim(text: &str) -> LimitClause {
        let expr = parse_expr_text(text).expect("test expression parses");
        LimitClause::LimitOffset { limit: Some(expr), offset: None, limit_by: Vec::new() }
    }

    #[test]
    fn merge_limit_rejects_two_limits() {
        let a = lim("1");
        let b = lim("2");
        let err = merge_limit(Some(&a), Some(&b)).expect_err("two LIMIT clauses must fail");
        assert_eq!(err.message, "multiple LIMIT clauses not allowed");
    }

    #[test]
    fn merge_limit_keeps_single_limit() {
        let a = lim("1");
        let merged = merge_limit(Some(&a), None).expect("single limit merges");
        assert_eq!(merged, Some(a));
    }

    #[test]
    fn output_alias_count_is_checked() {
        let mut output: Vec<OutputColumn> = Vec::new();
        assert!(apply_output_aliases(&mut output, &[]).is_ok());
        let err = apply_output_aliases(&mut output, &["a".to_string()]).expect_err("more aliases than columns");
        assert_eq!(err.message, "WITH query has 0 columns available but 1 columns specified");
    }

    #[test]
    fn with_ties_keyword_is_found_after_fetch() {
        let text = "SELECT k FROM t ORDER BY k FETCH FIRST 1 ROW WITH TIES FOR UPDATE SKIP LOCKED";
        let at = find_with_ties_keyword(text, text.find("ORDER BY").unwrap_or(0)).expect("WITH TIES present");
        assert_eq!(&text[at..at + 4], "WITH");
        assert_eq!(at + 1, 46);
    }

    #[test]
    fn with_ties_keyword_skips_identifiers_that_contain_with() {
        let text = "SELECT withdrawn FROM t ORDER BY withdrawn FETCH FIRST 1 ROW ONLY";
        assert!(find_with_ties_keyword(text, 0).is_none());
    }

    #[test]
    fn with_ties_without_order_reports_the_fetch_with_token() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap catalog");
        let ctx = crate::BindContext {
            env: &env,
            session: crate::BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        for prefix in [
            "SELECT 1 FETCH FIRST 2 ROW ",
            "SELECT 'é ROW WITH TIES' AS \"ROW WITH TIES\" FETCH FIRST ROWS /* ROW WITH TIES */\n",
            "SELECT (SELECT 1 ORDER BY 1 FETCH FIRST ROW WITH TIES) FETCH NEXT ROW ",
        ] {
            let sql = format!("{prefix}WiTh /* comment */ TiEs");
            let stmt = crate::parser::parse_one(&sql).expect("test SQL parses");
            let err = crate::bind(&stmt, &ctx).expect_err("WITH TIES requires ORDER BY");
            assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
            assert_eq!(err.message, "WITH TIES cannot be specified without ORDER BY clause");
            assert_eq!(err.position, Some(prefix.chars().count() as u32 + 1));
        }
    }

    #[test]
    fn self_join_ambiguity_reports_order_by_before_group_by() -> Result<()> {
        use pgarbor_catalog::testing;

        let (mut kv, env) = testing::bootstrapped()?;
        let ctx = crate::BindContext {
            env: &env,
            session: crate::BindSession { database: "postgres".to_string() },
            io_config: Default::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let create = crate::parser::parse_one("CREATE TABLE tm (a int, b int, c text, d text)")?;
        let BoundStatement::CreateTable(spec) = crate::bind(&create, &ctx)?.statement else {
            return Err(PgError::internal("expected a CREATE TABLE statement"));
        };
        let (_, next_env) = testing::run(&mut kv, &env, |txn| txn.create_table(&spec).map(|_| ()))?;
        let ctx = crate::BindContext { env: &next_env, ..ctx };

        for (sql, position) in [
            ("SELECT count(x.a) FROM tm x, tm y WHERE x.a = y.a GROUP BY b / 2 ORDER BY b / 2", 75),
            ("SELECT count(*) FROM tm x, tm y WHERE x.a = y.a GROUP BY b ORDER BY b", 69),
            ("SELECT count(*) FROM tm x, tm y WHERE x.a = y.a GROUP BY b", 58),
        ] {
            let stmt = crate::parser::parse_one(sql)?;
            let err = crate::bind(&stmt, &ctx).expect_err("unqualified b is ambiguous");
            assert_eq!(err.sqlstate, SqlState::AMBIGUOUS_COLUMN, "{sql}");
            assert_eq!(err.message, "column reference \"b\" is ambiguous", "{sql}");
            assert_eq!(err.position, Some(position), "{sql}");
        }
        let qualified = crate::parser::parse_one(
            "SELECT count(x.a) FROM tm x, tm y WHERE x.a = y.a GROUP BY x.b / 2 ORDER BY x.b / 2",
        )?;
        crate::bind(&qualified, &ctx)?;
        Ok(())
    }

    fn rel_entry(name: &str, rel_kind: RelKind) -> RangeEntry {
        RangeEntry {
            kind: RangeKind::Relation {
                oid: 16384,
                schema: "public".to_string(),
                name: name.to_string(),
                rel_kind,
                only: false,
                pseudo: None,
                sample: None,
            },
            alias: name.to_string(),
            columns: Vec::new(),
            lateral: false,
            visible: true,
            written_alias: false,
            access: crate::ir::AccessNeeded::default(),
        }
    }

    #[test]
    fn row_lock_rejects_matview_but_allows_plain_reference() {
        let range = vec![rel_entry("t", RelKind::Table), rel_entry("mv", RelKind::MatView)];
        // Unrestricted FOR SHARE locks every relation of the level, including the matview.
        assert!(check_lockable_relations(&range, &[]).is_err());
        // OF restricted to the table leaves the matview as a plain reference.
        assert!(check_lockable_relations(&range, &[1]).is_ok());
        assert!(check_lockable_relations(&range, &[2]).is_err());
    }
}

/// gram.y: a data-modifying statement is not a query body. The syntax error points at its leading keyword.
fn dml_in_query_body(b: &Binder, stmt: &sqlparser::ast::Statement, keyword: &str) -> PgError {
    use sqlparser::ast::Statement;
    let span = match stmt {
        Statement::Insert(i) => Some(i.insert_token.0.span),
        Statement::Update(u) => Some(u.update_token.0.span),
        Statement::Delete(d) => Some(d.delete_token.0.span),
        _ => None,
    };
    diag::syntax_error_near(keyword, span.and_then(|sp| b.pos_span(sp)))
}
