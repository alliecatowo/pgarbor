//! `SEARCH` and `CYCLE` clauses of a recursive WITH item (PG `rewriteSearchCycle.c`, checks of
//! `analyzeCTE`). Both terms of the UNION gain the extra columns: each is wrapped as
//! `SELECT w.*, <new columns> FROM (term) AS w(columns)`, and the recursive term also passes the
//! previous row's columns out of its self reference.

use std::borrow::Cow;
use pgarbor_common::{Result, SqlState};
use sqlparser::ast::{With,
    BinaryOperator, Cte, Distinct, Expr, Query, SelectItem, SelectItemQualifiedWildcardKind, SetExpr,
};

use super::context::{Binder, ExprCtx};
use super::{coerce, expr, order};
use crate::ir::{CycleClause, SearchClause, SearchCycle};
use crate::parser::unescape_marker_field;
use crate::table_layout::{SyntaxMarker, TableLayout};

#[path = "cte_search_helpers.rs"]
mod helpers;
pub(super) use helpers::{
    DEPTH_FIELD_NAME, apply_hidden_star, check_self_aliases, check_wrapper_columns,
    depth_record_fields, is_hidden_col_expr, is_hidden_col_id, push_hidden_star,
    restore_hidden_star,
};
use helpers::{
    error, malformed, no_join, own_name, parse_query_with_markers, quote, rebase_markers_into,
    record_depth_field, select_of, self_reference, wrap,
};

struct Search {
    position: u32,
    breadth: bool,
    sequence: String,
    columns: Vec<String>,
}

struct Cycle {
    position: u32,
    mark: String,
    path: String,
    to: String,
    default: String,
    default_position: u32,
    columns: Vec<String>,
}

impl Cycle {
    /// The TO and DEFAULT values as SQL, both of their common type, whose values can be told apart (PG `analyzeCTE`). CASE picks a
    /// common type from its ELSE before its THEN, so this spelling resolves TO first, as PG does.
    fn mark_values(&self, b: &mut Binder) -> Result<[String; 2]> {
        let (mut query, markers) = parse_query_with_markers(&format!("SELECT {}, {}", self.to, self.default))?;
        rebase_markers_into(b, &mut query, markers);
        let mut values = Vec::with_capacity(2);
        let positions = [self.position, self.default_position];
        for (item, position) in select_of(&mut query)?.projection.iter().zip(positions) {
            let SelectItem::UnnamedExpr(value) = item else { return Err(malformed()) };
            let mut arg = expr::bind_arg(b, value, ExprCtx::select_list())?;
            // A position in this scratch query means nothing in the statement.
            arg.pos = (position != 0).then_some(position);
            values.push(arg);
        }
        let (_, ty) = coerce::coerce_to_common(b, values, "CYCLE")?;
        order::require_equality_op(b, ty, None)?;
        let (to, default) = (&self.to, &self.default);
        Ok([false, true].map(|then| format!("CASE WHEN {then} THEN {default} ELSE {to} END")))
    }
}

pub(super) struct Clauses {
    search: Option<Search>,
    cycle: Option<Cycle>,
}

/// Move each placeholder item's marker into `from` of the item it follows, where [`Clauses::of`] reads
/// it, and drop the placeholder.
pub(super) fn fold<'a>(with: &'a With, layout: Option<&TableLayout>) -> Cow<'a, With> {
    if !with.cte_tables.iter().any(|cte| is_placeholder(cte, layout)) {
        return Cow::Borrowed(with);
    }
    let mut folded = with.clone();
    folded.cte_tables.clear();
    for cte in &with.cte_tables {
        match folded.cte_tables.last_mut() {
            Some(owner) if is_placeholder(cte, layout) => owner.from = Some(cte.alias.name.clone()),
            _ => folded.cte_tables.push(cte.clone()),
        }
    }
    Cow::Owned(folded)
}

/// Whether the item only carries the `SEARCH` / `CYCLE` clauses of the one before it.
pub(super) fn is_placeholder(cte: &Cte, layout: Option<&TableLayout>) -> bool {
    layout.is_some_and(|l| matches!(l.syntax_marker(cte.alias.name.span), Some(SyntaxMarker::CteSearchCycle(_))))
}

impl Clauses {
    /// What the deparser needs to print the clauses again.
    pub(super) fn bound(&self) -> SearchCycle {
        SearchCycle {
            search: self.search.as_ref().map(|s| SearchClause {
                breadth: s.breadth,
                columns: s.columns.clone(),
                sequence: s.sequence.clone(),
            }),
            cycle: self.cycle.as_ref().map(|c| CycleClause {
                columns: c.columns.clone(),
                mark: c.mark.clone(),
                path: c.path.clone(),
            }),
        }
    }

    /// The clauses `parser::mark_cte_search_cycle` recorded on the item.
    pub(super) fn of(cte: &Cte, layout: Option<&TableLayout>) -> Result<Option<Clauses>> {
        let Some(SyntaxMarker::CteSearchCycle(marked)) =
            cte.from.as_ref().and_then(|f| layout.and_then(|l| l.syntax_marker(f.span)))
        else {
            return Ok(None);
        };
        let mut out = Clauses { search: None, cycle: None };
        for record in marked.split('\x1e').filter(|r| !r.is_empty()) {
            let fields: Vec<&str> = record.split('\x1f').collect();
            let owned = |from: usize| fields.iter().skip(from).map(|s| unescape_marker_field(s)).collect::<Vec<_>>();
            match fields.as_slice() {
                ["S", position, order, sequence, ..] => {
                    out.search = Some(Search {
                        position: position.parse().map_err(|_| malformed())?,
                        breadth: *order == "B",
                        sequence: unescape_marker_field(sequence),
                        columns: owned(4),
                    });
                }
                ["C", position, mark, path, to, default, default_position, ..] => {
                    out.cycle = Some(Cycle {
                        position: position.parse().map_err(|_| malformed())?,
                        mark: unescape_marker_field(mark),
                        path: unescape_marker_field(path),
                        to: unescape_marker_field(to),
                        default: unescape_marker_field(default),
                        default_position: default_position.parse().map_err(|_| malformed())?,
                        columns: owned(7),
                    });
                }
                _ => return Err(malformed()),
            }
        }
        Ok(Some(out))
    }

    pub(super) fn position(&self) -> Option<u32> {
        let p = self.search.as_ref().map(|s| s.position).or_else(|| self.cycle.as_ref().map(|c| c.position));
        p.filter(|&p| p != 0)
    }

    fn check(&self, columns: &[String]) -> Result<()> {
        let listed = |what: &str, names: &[String], position: u32| -> Result<()> {
            for (i, n) in names.iter().enumerate() {
                if !columns.contains(n) {
                    let m = format!("{what} column \"{n}\" not in WITH query column list");
                    return Err(error(SqlState::SYNTAX_ERROR, m, position));
                }
                if names.iter().take(i).any(|p| p == n) {
                    let m = format!("{what} column \"{n}\" specified more than once");
                    return Err(error(SqlState::DUPLICATE_COLUMN, m, position));
                }
            }
            Ok(())
        };
        let fresh = |what: &str, n: &String, position: u32| -> Result<()> {
            if columns.contains(n) {
                let m = format!("{what} column name \"{n}\" already used in WITH query column list");
                return Err(error(SqlState::SYNTAX_ERROR, m, position));
            }
            Ok(())
        };
        if let Some(s) = &self.search {
            listed("search", &s.columns, s.position)?;
            fresh("search sequence", &s.sequence, s.position)?;
        }
        if let Some(c) = &self.cycle {
            listed("cycle", &c.columns, c.position)?;
            fresh("cycle mark", &c.mark, c.position)?;
            fresh("cycle path", &c.path, c.position)?;
            if c.mark == c.path {
                let m = "cycle mark column name and cycle path column name are the same".to_string();
                return Err(error(SqlState::SYNTAX_ERROR, m, c.position));
            }
        }
        if let (Some(s), Some(c)) = (&self.search, &self.cycle) {
            for (what, n) in [("mark", &c.mark), ("path", &c.path)] {
                if s.sequence == *n {
                    let m = format!("search sequence column name and cycle {what} column name are the same");
                    return Err(error(SqlState::SYNTAX_ERROR, m, s.position));
                }
            }
        }
        Ok(())
    }

    /// The two UNION terms with the added columns. `columns` are the item's own column names.
    pub(super) fn rewrite(
        &self,
        b: &mut Binder,
        name: &str,
        columns: &[String],
        left: &Query,
        right: &SetExpr,
    ) -> Result<(Query, SetExpr)> {
        self.check(columns)?;
        if let Some(c) = &self.cycle {
            c.mark_values(b)?;
        }
        let unsupported_side = |side: &str| {
            let m = format!("with a SEARCH or CYCLE clause, the {side} side of the UNION must be a SELECT");
            error(SqlState::FEATURE_NOT_SUPPORTED, m, 0)
        };
        if !matches!(left.body.as_ref(), SetExpr::Select(_) | SetExpr::Values(_)) {
            return Err(unsupported_side("left"));
        }
        let not_at_top = || {
            let m = format!(
                "with a SEARCH or CYCLE clause, the recursive reference to WITH query \"{name}\" must be at the top level of its right-hand SELECT"
            );
            error(SqlState::FEATURE_NOT_SUPPORTED, m, 0)
        };
        let select = match right {
            SetExpr::Select(select) => select,
            // A parenthesized query is one side as long as it is no set operation itself.
            SetExpr::Query(q) if !matches!(q.body.as_ref(), SetExpr::SetOperation { .. }) => return Err(not_at_top()),
            _ => return Err(unsupported_side("right")),
        };
        let mut select = select.clone();
        // The alias the recursive term knows the item by.
        let mut alias = None;
        for twj in &select.from {
            for factor in std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)) {
                if let Some(found) = self_reference(b, factor, name)? {
                    alias = Some(found);
                }
            }
        }
        let Some((alias, renamed, from_join)) = alias else { return Err(not_at_top()) };
        // A wildcard over the self reference would also expand the added columns, so it is expanded
        // to the item's own columns first. When `from_join` is true, `alias.*` covers all joined
        // tables and `hidden_from_star` already excludes the hidden SEARCH/CYCLE columns.
        let self_columns = |b: &mut Binder<'_>| -> Result<Vec<SelectItem>> {
            let visible = renamed.iter().chain(columns.iter().skip(renamed.len()));
            let list = visible.map(|c| format!("{}.{}", quote(&alias), quote(c))).collect::<Vec<_>>();
            let (mut q, markers) = parse_query_with_markers(&format!("SELECT {}", list.join(", ")))?;
            rebase_markers_into(b, &mut q, markers);
            Ok(std::mem::take(&mut select_of(&mut q)?.projection))
        };
        let single_self = matches!(select.from.as_slice(), [t] if t.joins.is_empty() && no_join(&t.relation));
        let mut projection = Vec::with_capacity(select.projection.len());
        for item in std::mem::take(&mut select.projection) {
            match &item {
                SelectItem::Wildcard(_) if single_self => projection.extend(self_columns(b)?),
                SelectItem::Wildcard(_) => projection.push(item),
                SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(n), _)
                    if !from_join && n.0.last().and_then(|p| p.as_ident()).is_some_and(|i| b.ident(i) == alias) =>
                {
                    projection.extend(self_columns(b)?);
                }
                _ => projection.push(item),
            }
        }
        select.projection = projection;

        // The wrapper of the recursive term passes the item's columns on by reference, which a name
        // declared twice cannot be, so such a column goes by its position inside it. A column the
        // clauses name keeps its name, and stays ambiguous.
        let named = |c: &String| {
            self.search.as_ref().is_some_and(|s| s.columns.contains(c))
                || self.cycle.as_ref().is_some_and(|y| y.columns.contains(c))
        };
        let passed: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let repeated = columns.iter().filter(|other| *other == c).count() > 1;
                if repeated && !named(c) { own_name("column", i, columns) } else { c.clone() }
            })
            .collect();

        // PG builds these clauses from the built-in functions, types and operators themselves, so the
        // generated text names them in `pg_catalog`: the search path must not choose others.
        let w = |c: &String| format!("\"*w*\".{}", quote(c));
        let row = |names: &[String]| format!("ROW({})", names.iter().map(w).collect::<Vec<_>>().join(", "));
        let mut left_items = vec!["\"*w*\".*".to_string()];
        let mut right_items = vec!["\"*w*\".*".to_string()];
        // Previous values, passed out of the self reference under hidden names.
        let mut hidden: Vec<String> = Vec::new();
        let mut previous: Vec<String> = Vec::new();
        let mut inner_columns = passed.clone();
        let mut pass = |column: &String| -> (String, String) {
            let h = own_name("previous", hidden.len(), columns);
            previous.push(format!("SELECT {}.{} AS {}", quote(&alias), quote(column), quote(&h)));
            hidden.push(h.clone());
            (h.clone(), w(&h))
        };
        if let Some(s) = &self.search {
            let seq = quote(&s.sequence);
            let (prev_col, prev) = pass(&s.sequence);
            let cols = s.columns.iter().map(w).collect::<Vec<_>>().join(", ");
            if s.breadth {
                // PG `rewriteSearchCycle.c`: field 1 of the breadth-first sequence record is `"*DEPTH*"` (int8),
                // incremented in the recursive term with `int8inc((seq)."*DEPTH*")`.
                record_depth_field(b, name, &prev_col);
                left_items.push(format!("ROW(0::pg_catalog.int8, {cols}) AS {seq}"));
                right_items.push(format!("ROW(pg_catalog.int8inc(({prev}).\"{DEPTH_FIELD_NAME}\"), {cols}) AS {seq}"));
            } else {
                left_items.push(format!("ARRAY[{}] AS {seq}", row(&s.columns)));
                right_items.push(format!("pg_catalog.array_cat({prev}, ARRAY[{}]) AS {seq}", row(&s.columns)));
            }
        }
        let mut stop = None;
        if let Some(c) = &self.cycle {
            let [to, default] = c.mark_values(b)?;
            let (mark, path) = (quote(&c.mark), quote(&c.path));
            pass(&c.mark);
            let (_, prev) = pass(&c.path);
            let key = row(&c.columns);
            left_items.push(format!("{default} AS {mark}"));
            left_items.push(format!("ARRAY[{key}] AS {path}"));
            let seen = format!("{key} OPERATOR(pg_catalog.=) ANY({prev})");
            right_items.push(format!("CASE WHEN {seen} THEN {to} ELSE {default} END AS {mark}"));
            right_items.push(format!("pg_catalog.array_cat({prev}, ARRAY[{key}]) AS {path}"));
            stop = Some(format!("SELECT {}.{mark} OPERATOR(pg_catalog.<>) {to}", quote(&alias)));
        }
        inner_columns.extend(hidden);
        // DISTINCT must not compare the previous values: PG adds them as columns outside its keys. Make
        // the keys the term's own columns.
        if matches!(select.distinct, Some(Distinct::Distinct)) {
            let keys = (1..=columns.len()).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
            let (mut q, markers) = parse_query_with_markers(&format!("SELECT DISTINCT ON ({keys}) 1"))?;
            rebase_markers_into(b, &mut q, markers);
            select.distinct = select_of(&mut q)?.distinct.take();
        }
        for sql in previous {
            let (mut q, markers) = parse_query_with_markers(&sql)?;
            rebase_markers_into(b, &mut q, markers);
            select.projection.append(&mut select_of(&mut q)?.projection);
        }
        if let Some(sql) = stop {
            let (mut q, markers) = parse_query_with_markers(&sql)?;
            rebase_markers_into(b, &mut q, markers);
            let Some(SelectItem::UnnamedExpr(cond)) = select_of(&mut q)?.projection.pop() else {
                return Err(malformed());
            };
            select.selection = Some(match select.selection.take() {
                Some(old) => Expr::BinaryOp {
                    left: Box::new(Expr::Nested(Box::new(old))),
                    op: BinaryOperator::And,
                    right: Box::new(cond),
                },
                None => cond,
            });
        }

        // The outer list names the item's own columns, not the hidden ones.
        right_items.remove(0);
        let mut visible: Vec<String> = passed.iter().map(w).collect();
        visible.append(&mut right_items);
        let new_left = wrap(b, &left_items.join(", "), columns, (*left.body).clone(), left)?;
        let new_right = wrap(b, &visible.join(", "), &inner_columns, SetExpr::Select(select), left)?;
        Ok((new_left, *new_right.body))
    }
}

#[cfg(test)]
#[path = "cte_search_tests.rs"]
mod extra_tests;

#[cfg(test)]
#[path = "cte_search_unit_tests.rs"]
mod tests;
