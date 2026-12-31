//! SELECT block binding, query clause validation, and locking clauses, split from `select.rs`.
use pgarbor_catalog::model::RelKind;
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    Distinct, LimitClause, LockClause, NonBlock, OrderByExpr, OrderByKind, Query, Select, SelectFlavor, Spanned,
};

use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::{coerce, expr, from, group, order, target, virtual_wrap, window};
use super::{order_by_items, SelectBlock};
use crate::diag;
use crate::ir::{
    BoundExpr, BoundSelect, DistinctSpec, ExprKind, GroupBy, LockWait, LockingClause, OutputColumn, QueryBody,
    RangeEntry, RangeKind, XmlOp,
};
use crate::locking;

/// Non-PostgreSQL query clauses: syntax errors naming the keyword (42601).
pub(super) fn reject_query_clauses(q: &Query) -> Result<()> {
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
pub(super) fn reject_ties_with_skip_locked(b: &Binder, q: &Query) -> Result<()> {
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
            if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"TIES") && rest.as_bytes().get(4).is_none_or(|&c| !is_word(c)) {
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

pub(super) fn bind_select_in_scope(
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
            let clause = locking::decode(b.table_layout.as_ref(), lock)?.0.clause();
            let flags = LockFlags { having: having.is_some(), has_aggs, has_windows: false, has_target_srfs: false };
            check_lockable(&distinct, &group_by, flags, clause)?;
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
pub(super) enum LockSite<'a> {
    /// With the aliases of its joins.
    Select(&'a BoundSelect, &'a [String]),
    Values,
    SetOp,
}

/// Apply `locking` to the entries of `sel` it names: what a row lock needs of them.
pub(super) fn lock_entries(b: &mut Binder, sel: &mut BoundSelect, locking: &[LockingClause]) -> Result<()> {
    for (i, entry) in sel.range_table.iter_mut().enumerate() {
        let index = i as u32 + 1;
        if locking.iter().any(|l| l.of.is_empty() || l.of.contains(&index)) {
            super::super::rls::add_locking_quals(b, entry)?;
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
    if let RangeKind::Subquery { query } = &mut entry.kind
        && let QueryBody::Select(sel) = &mut query.body {
            sel.range_table.iter_mut().for_each(mark_locked);
        }
}

/// PG refuses a locking clause on a set operation, or on one of its arms, before it looks at the rest.
pub(in crate::binder) fn refuse_locks_in_set_operation(
    layout: Option<&crate::table_layout::TableLayout>,
    locks: &[LockClause],
) -> Result<()> {
    let Some(lock) = locks.first() else { return Ok(()) };
    Err(diag::locking_not_allowed(locking::decode(layout, lock)?.0.clause(), "UNION/INTERSECT/EXCEPT", None))
}

pub(super) fn bind_locking(b: &mut Binder, locks: &[LockClause], site: LockSite<'_>) -> Result<Vec<LockingClause>> {
    let mut out: Vec<LockingClause> = Vec::with_capacity(locks.len());
    for lock in locks {
        let (strength, names) = locking::decode(b.table_layout.as_ref(), lock)?;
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
                if locking::is_qualified(b.table_layout.as_ref(), id) {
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
                        of.push(idx as u32 + 1);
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
pub(super) fn drop_made_up_aliases(b: &Binder, range_table: &mut [RangeEntry]) {
    for entry in range_table {
        if let RangeKind::Relation { name, pseudo: None, .. } = &entry.kind {
            if !entry.written_alias && entry.alias != *name && b.env.stored_alias_is_generated(&entry.alias) {
                entry.alias.clone_from(name);
            } else if entry.written_alias
                && let Some(written) = b.env.stored_written_alias(&entry.alias) {
                    entry.alias = written;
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
    let flags = LockFlags {
        having: s.having.is_some(),
        has_aggs: s.has_aggs,
        has_windows: s.has_windows,
        has_target_srfs: s.has_target_srfs,
    };
    check_lockable(&s.distinct, &s.group_by, flags, clause)
}

#[derive(Clone, Copy)]
struct LockFlags {
    having: bool,
    has_aggs: bool,
    has_windows: bool,
    has_target_srfs: bool,
}

/// [`check_select_lockable`] for a SELECT that is not complete yet.
fn check_lockable(
    distinct: &DistinctSpec,
    group_by: &GroupBy,
    flags: LockFlags,
    clause: &str,
) -> Result<()> {
    let what = if !matches!(distinct, DistinctSpec::None) {
        "DISTINCT clause"
    } else if !group_by.exprs.is_empty() || group_by.sets.is_some() {
        "GROUP BY clause"
    } else if flags.having {
        "HAVING clause"
    } else if flags.has_aggs {
        "aggregate functions"
    } else if flags.has_windows {
        "window functions"
    } else if flags.has_target_srfs {
        "set-returning functions in the target list"
    } else {
        return Ok(());
    };
    Err(diag::locking_not_allowed(clause, what, None))
}

#[cfg(test)]
mod tests {
    use super::super::{apply_output_aliases, merge_limit};
    use super::*;
    use crate::ir::BoundStatement;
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
pub(super) fn dml_in_query_body(b: &Binder, stmt: &sqlparser::ast::Statement, keyword: &str) -> PgError {
    use sqlparser::ast::Statement;
    let span = match stmt {
        Statement::Insert(i) => Some(i.insert_token.0.span),
        Statement::Update(u) => Some(u.update_token.0.span),
        Statement::Delete(d) => Some(d.delete_token.0.span),
        _ => None,
    };
    diag::syntax_error_near(keyword, span.and_then(|sp| b.pos_span(sp)))
}
