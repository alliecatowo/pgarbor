//! Scratch-state helpers (hidden star / breadth-first depth field) and AST/template rewriting
//! helpers for [`super`] (`SEARCH` and `CYCLE` clauses of recursive CTEs).

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeId;
use sqlparser::ast::{Expr, Query, Select, SetExpr, Statement, TableAlias, TableFactor};

use super::super::context::Binder;
use crate::ir::{BoundExpr, ExprKind, QueryBody, RangeEntry, RangeKind};
use crate::parser::Parsed;
use crate::table_layout::{SyntaxMarkerEntry, TableLayout};

/// Internal field name PG `rewriteSearchCycle.c` assigns to the depth counter of `SEARCH BREADTH FIRST`.
pub(in crate::binder) const DEPTH_FIELD_NAME: &str = "*DEPTH*";
const DEPTH_SCRATCH_KEY: &str = "cte_search.depth_fields";
const HIDDEN_STAR_SCRATCH_KEY: &str = "cte_search.hidden_star";

pub(in crate::binder) fn push_hidden_star(b: &mut Binder<'_>, frame: usize, cte_index: u32, orig_len: usize) -> Option<String> {
    let saved = b.scratch.get(HIDDEN_STAR_SCRATCH_KEY).cloned();
    let slot = b.scratch.entry(HIDDEN_STAR_SCRATCH_KEY).or_default();
    if !slot.is_empty() {
        slot.push('\x1e');
    }
    slot.push_str(&format!("{frame}:{cte_index}:{orig_len}:{}", b.scopes.len()));
    saved
}

pub(in crate::binder) fn restore_hidden_star(b: &mut Binder<'_>, saved: Option<String>) {
    match saved {
        Some(v) => {
            b.scratch.insert(HIDDEN_STAR_SCRATCH_KEY, v);
        }
        None => {
            b.scratch.remove(HIDDEN_STAR_SCRATCH_KEY);
        }
    }
}

fn hidden_star_orig_len(b: &Binder<'_>, frame: usize, cte_index: u32) -> Option<usize> {
    let raw = b.scratch.get(HIDDEN_STAR_SCRATCH_KEY)?;
    for entry in raw.split('\x1e').rev() {
        let mut parts = entry.split(':');
        let f = parts.next()?.parse::<usize>().ok()?;
        let i = parts.next()?.parse::<u32>().ok()?;
        let len = parts.next()?.parse::<usize>().ok()?;
        if f == frame && i == cte_index {
            return Some(len);
        }
    }
    None
}

pub(in crate::binder) fn apply_hidden_star(b: &mut Binder<'_>, frame: usize, cte_index: u32, rt: u32) {
    let Some(orig_len) = hidden_star_orig_len(b, frame, cte_index) else { return };
    let Ok(sc) = b.scope_mut() else { return };
    let Some(item) = sc.namespace.iter_mut().rev().find(|ns| ns.rt_index == Some(rt)) else { return };
    for col in item.columns.iter_mut().skip(orig_len) {
        col.hidden_from_star = true;
    }
}

pub(in crate::binder) fn check_self_aliases(
    b: &Binder<'_>,
    frame: usize,
    cte_index: u32,
    recursive_self: bool,
    entry_alias: &str,
    alias: &TableAlias,
) -> Result<()> {
    if !recursive_self || alias.columns.is_empty() || alias.columns.iter().any(|c| c.data_type.is_some()) {
        return Ok(());
    }
    let Some(orig_len) = hidden_star_orig_len(b, frame, cte_index) else { return Ok(()) };
    if alias.columns.len() > orig_len {
        return Err(crate::diag::too_many_column_aliases(entry_alias, orig_len, alias.columns.len(), None));
    }
    Ok(())
}

pub(in crate::binder) fn check_wrapper_columns(b: &Binder<'_>, alias: &str, got: usize, expected: usize) -> Result<()> {
    if alias != "*w*" || got == expected {
        return Ok(());
    }
    let Some(raw) = b.scratch.get(HIDDEN_STAR_SCRATCH_KEY) else { return Ok(()) };
    let depth = b.scopes.len();
    let active = raw.split('\x1e').any(|e| e.rsplit(':').next().and_then(|d| d.parse::<usize>().ok()) == Some(depth.saturating_sub(1)));
    if active {
        return Err(error(SqlState::SYNTAX_ERROR, "each UNION query must have the same number of columns".to_string(), 0));
    }
    Ok(())
}

pub(in crate::binder) fn is_hidden_col_id(b: &Binder<'_>, rt: &[RangeEntry], rt_index: u32, attnum: u32) -> bool {
    let Some(entry) = rt.get((rt_index as usize).wrapping_sub(1)) else { return false };
    let RangeKind::Cte { frame, cte_index, recursive_self: true, .. } = entry.kind else { return false };
    let Some(orig_len) = hidden_star_orig_len(b, frame, cte_index) else { return false };
    usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).is_some_and(|i| i >= orig_len)
}

pub(in crate::binder) fn is_hidden_col_expr(b: &Binder<'_>, rt: &[RangeEntry], value: &BoundExpr) -> bool {
    let ExprKind::Column(var) = &value.kind else { return false };
    if var.levels_up != 0 {
        return false;
    }
    let Ok(attnum) = u32::try_from(var.attnum) else { return false };
    is_hidden_col_id(b, rt, var.rt_index, attnum)
}

pub(super) fn record_depth_field(b: &mut Binder, cte_name: &str, prev_col: &str) {
    let entry = format!("{}:{}:{}{}", prev_col.len(), cte_name.len(), prev_col, cte_name);
    let slot = b.scratch.entry(DEPTH_SCRATCH_KEY).or_default();
    if !slot.is_empty() {
        slot.push('\x1e');
    }
    slot.push_str(&entry);
}

fn has_depth_field(b: &Binder<'_>, cte_name: &str, prev_col: &str) -> bool {
    let Some(raw) = b.scratch.get(DEPTH_SCRATCH_KEY) else { return false };
    let target = format!("{}:{}:{}{}", prev_col.len(), cte_name.len(), prev_col, cte_name);
    raw.split('\x1e').any(|entry| entry == target)
}

/// While binding the recursive term of a `SEARCH BREADTH FIRST` rewrite, expose the hidden `"*DEPTH*"`
/// field (type `int8`) on the wrapper's previous sequence column so `int8inc((seq)."*DEPTH*")` binds
/// cleanly as a `FieldSelect` without exposing `"*DEPTH*"` to user queries.
pub(in crate::binder) fn depth_record_fields(
    b: &Binder<'_>,
    levels: &[&[RangeEntry]],
    value: &BoundExpr,
) -> Option<Vec<(String, TypeId)>> {
    let ExprKind::Column(var) = &value.kind else { return None };
    let level = levels.len().checked_sub(1 + var.levels_up as usize)?;
    let entry = levels.get(level)?.get((var.rt_index as usize).checked_sub(1)?)?;
    if entry.alias != "*w*" {
        return None;
    }
    let col_idx = usize::try_from(var.attnum).ok()?.checked_sub(1)?;
    let prev_col = &entry.columns.get(col_idx)?.name;
    let RangeKind::Subquery { query } = &entry.kind else { return None };
    let QueryBody::Select(sel) = &query.body else { return None };
    let target = sel.target_list.iter().filter(|t| !t.junk).nth(col_idx)?;
    let ExprKind::Column(inner) = &target.expr.kind else { return None };
    if inner.levels_up != 0 {
        return None;
    }
    let inner_entry = sel.range_table.get((inner.rt_index as usize).checked_sub(1)?)?;
    let RangeKind::Cte { cte_index, frame, .. } = &inner_entry.kind else { return None };
    let cte = b.cte_frames.get(*frame)?.entries.get(*cte_index as usize)?;
    if !cte.in_progress || !cte.recursive || !has_depth_field(b, &cte.name, prev_col) {
        return None;
    }
    Some(vec![(DEPTH_FIELD_NAME.to_string(), TypeId::INT8)])
}

pub(super) fn malformed() -> PgError {
    PgError::internal("malformed SEARCH/CYCLE marker")
}

pub(super) fn error(state: SqlState, message: String, position: u32) -> PgError {
    let e = PgError::new(state, message);
    if position == 0 {
        e
    } else {
        e.with_position(position)
    }
}

pub(super) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn parse_query_with_markers(sql: &str) -> Result<(Query, Vec<SyntaxMarkerEntry>)> {
    let parsed = crate::parser::parse_one(sql).map_err(|mut e| { e.position = None; e })?;
    let markers = parsed.table_layout.map(|l| l.syntax_markers).unwrap_or_default();
    match parsed.parsed {
        Parsed::Ast(stmt) => match *stmt {
            Statement::Query(q) => Ok((*q, markers)),
            _ => Err(malformed()),
        },
        Parsed::Extra(_) => Err(malformed()),
    }
}

/// Rebase marker spans produced by re-parsing synthetic SQL onto line-0 spans so they can never
/// collide with real user-statement spans in `b.table_layout`.
pub(super) fn rebase_markers_into(b: &mut Binder<'_>, query: &mut Query, markers: Vec<SyntaxMarkerEntry>) {
    if markers.is_empty() {
        return;
    }
    let layout = b.table_layout.get_or_insert_with(TableLayout::default);
    let mut seq = layout
        .syntax_markers
        .iter()
        .filter(|e| e.span.start.line == 0)
        .map(|e| e.span.start.column)
        .max()
        .unwrap_or(0);
    let mut remapped: Vec<(sqlparser::tokenizer::Span, sqlparser::tokenizer::Span)> = Vec::with_capacity(markers.len());
    for entry in markers {
        seq = seq.saturating_add(1);
        let loc = sqlparser::tokenizer::Location::new(0, seq);
        let new_span = sqlparser::tokenizer::Span::new(loc, loc);
        remapped.push((entry.span, new_span));
        layout.syntax_markers.push(SyntaxMarkerEntry { span: new_span, marker: entry.marker });
    }
    let _ = sqlparser::ast::visit_expressions_mut(query, |e| {
        match e {
            Expr::Identifier(id) => {
                if let Some((_, new_span)) = remapped.iter().find(|(old, _)| *old == id.span) {
                    id.span = *new_span;
                }
            }
            Expr::Function(f) => {
                for part in &mut f.name.0 {
                    if let sqlparser::ast::ObjectNamePart::Identifier(id) = part
                        && let Some((_, new_span)) = remapped.iter().find(|(old, _)| *old == id.span) {
                            id.span = *new_span;
                        }
                }
            }
            _ => {}
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
}

pub(super) fn select_of(query: &mut Query) -> Result<&mut Select> {
    match query.body.as_mut() {
        SetExpr::Select(s) => Ok(s),
        _ => Err(PgError::internal("SEARCH/CYCLE template is not a SELECT")),
    }
}

/// The name under which `factor` exposes the columns of the WITH item `name`, if it holds a reference
/// to it at this query level: in parentheses too (PG `rewriteSearchCycle` searches the level's range
/// table), but not in a sub-query. An alias of a join hides the names inside it.
/// The alias the recursive term knows the item by, the names its column alias list gives the columns,
/// and whether the reference traversed a join (in which case wildcards rely on `hidden_from_star`).
pub(super) fn self_reference(b: &mut Binder, factor: &TableFactor, name: &str) -> Result<Option<(String, Vec<String>, bool)>> {
    match factor {
        TableFactor::Table { name: table, alias, .. } => {
            let [part] = table.0.as_slice() else { return Ok(None) };
            if part.as_ident().is_none_or(|i| b.ident(i) != name) {
                return Ok(None);
            }
            Ok(Some(match alias {
                Some(a) => (b.ident(&a.name), a.columns.iter().map(|c| b.ident(&c.name)).collect(), false),
                None => (name.to_string(), Vec::new(), false),
            }))
        }
        TableFactor::NestedJoin { table_with_joins: twj, alias } => {
            let mut found = None;
            for inner in std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)) {
                if let Some(inner) = self_reference(b, inner, name)? {
                    found = Some(inner);
                }
            }
            let is_join = !twj.joins.is_empty();
            match alias {
                Some(a) => Ok(found.map(|(_, columns, inner_join)| {
                    let from_join = is_join || inner_join;
                    let renamed = if from_join {
                        Vec::new()
                    } else if !a.columns.is_empty() {
                        a.columns.iter().map(|c| b.ident(&c.name)).collect()
                    } else {
                        columns
                    };
                    (b.ident(&a.name), renamed, from_join)
                })),
                None => Ok(found.map(|(n, columns, inner_join)| (n, columns, is_join || inner_join))),
            }
        }
        _ => Ok(None),
    }
}

/// Whether a FROM item is one relation, maybe in parentheses, and no join.
pub(super) fn no_join(factor: &TableFactor) -> bool {
    match factor {
        TableFactor::NestedJoin { table_with_joins: t, .. } => t.joins.is_empty() && no_join(&t.relation),
        _ => true,
    }
}

/// A name for a column of the rewrite's own, `*kind n*`, lengthened until no column in `taken` has it.
/// Short, so that truncation to `NAMEDATALEN` cannot make two of them equal.
pub(super) fn own_name(kind: &str, n: usize, taken: &[String]) -> String {
    let mut name = format!("*{kind} {n}*");
    while taken.contains(&name) {
        name.push('*');
    }
    name
}

/// `SELECT items FROM (term) AS w(columns)`.
pub(super) fn wrap(b: &mut Binder<'_>, items: &str, columns: &[String], term: SetExpr, template: &Query) -> Result<Query> {
    let list = columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
    let (mut outer, markers) = parse_query_with_markers(&format!("SELECT {items} FROM (SELECT 1) AS \"*w*\"({list})"))?;
    rebase_markers_into(b, &mut outer, markers);
    let from = select_of(&mut outer)?.from.first_mut().ok_or_else(malformed)?;
    let TableFactor::Derived { subquery, .. } = &mut from.relation else {
        return Err(malformed());
    };
    let mut inner = template.clone();
    inner.with = None;
    inner.body = Box::new(term);
    **subquery = inner;
    let mut out = template.clone();
    out.body = outer.body;
    Ok(out)
}
