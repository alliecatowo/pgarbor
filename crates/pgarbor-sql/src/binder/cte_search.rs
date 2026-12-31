//! `SEARCH` and `CYCLE` clauses of a recursive WITH item (PG `rewriteSearchCycle.c`, checks of
//! `analyzeCTE`). Both terms of the UNION gain the extra columns: each is wrapped as
//! `SELECT w.*, <new columns> FROM (term) AS w(columns)`, and the recursive term also passes the
//! previous row's columns out of its self reference.

use std::borrow::Cow;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeId;
use sqlparser::ast::{With,
    BinaryOperator, Cte, Distinct, Expr, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, Statement,
    TableAlias, TableFactor,
};

use super::context::{Binder, ExprCtx};
use super::{coerce, expr, order};
use crate::ir::{BoundExpr, CycleClause, ExprKind, QueryBody, RangeEntry, RangeKind, SearchClause, SearchCycle};
use crate::parser::{unescape_marker_field, Parsed};
use crate::table_layout::{SyntaxMarker, SyntaxMarkerEntry, TableLayout};

/// Internal field name PG `rewriteSearchCycle.c` assigns to the depth counter of `SEARCH BREADTH FIRST`.
pub(super) const DEPTH_FIELD_NAME: &str = "*DEPTH*";
const DEPTH_SCRATCH_KEY: &str = "cte_search.depth_fields";
const HIDDEN_STAR_SCRATCH_KEY: &str = "cte_search.hidden_star";

pub(super) fn push_hidden_star(b: &mut Binder<'_>, frame: usize, cte_index: u32, orig_len: usize) -> Option<String> {
    let saved = b.scratch.get(HIDDEN_STAR_SCRATCH_KEY).cloned();
    let slot = b.scratch.entry(HIDDEN_STAR_SCRATCH_KEY).or_default();
    if !slot.is_empty() {
        slot.push('\x1e');
    }
    slot.push_str(&format!("{frame}:{cte_index}:{orig_len}:{}", b.scopes.len()));
    saved
}

pub(super) fn restore_hidden_star(b: &mut Binder<'_>, saved: Option<String>) {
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

pub(super) fn apply_hidden_star(b: &mut Binder<'_>, frame: usize, cte_index: u32, rt: u32) {
    let Some(orig_len) = hidden_star_orig_len(b, frame, cte_index) else { return };
    let Ok(sc) = b.scope_mut() else { return };
    let Some(item) = sc.namespace.iter_mut().rev().find(|ns| ns.rt_index == Some(rt)) else { return };
    for col in item.columns.iter_mut().skip(orig_len) {
        col.hidden_from_star = true;
    }
}

pub(super) fn check_self_aliases(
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

pub(super) fn check_wrapper_columns(b: &Binder<'_>, alias: &str, got: usize, expected: usize) -> Result<()> {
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

pub(super) fn is_hidden_col_id(b: &Binder<'_>, rt: &[RangeEntry], rt_index: u32, attnum: u32) -> bool {
    let Some(entry) = rt.get((rt_index as usize).wrapping_sub(1)) else { return false };
    let RangeKind::Cte { frame, cte_index, recursive_self: true, .. } = entry.kind else { return false };
    let Some(orig_len) = hidden_star_orig_len(b, frame, cte_index) else { return false };
    usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).is_some_and(|i| i >= orig_len)
}

pub(super) fn is_hidden_col_expr(b: &Binder<'_>, rt: &[RangeEntry], value: &BoundExpr) -> bool {
    let ExprKind::Column(var) = &value.kind else { return false };
    if var.levels_up != 0 {
        return false;
    }
    let Ok(attnum) = u32::try_from(var.attnum) else { return false };
    is_hidden_col_id(b, rt, var.rt_index, attnum)
}

fn record_depth_field(b: &mut Binder, cte_name: &str, prev_col: &str) {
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
pub(super) fn depth_record_fields(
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

fn malformed() -> PgError {
    PgError::internal("malformed SEARCH/CYCLE marker")
}

fn error(state: SqlState, message: String, position: u32) -> PgError {
    let e = PgError::new(state, message);
    if position == 0 {
        e
    } else {
        e.with_position(position)
    }
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn parse_query_with_markers(sql: &str) -> Result<(Query, Vec<SyntaxMarkerEntry>)> {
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
fn rebase_markers_into(b: &mut Binder<'_>, query: &mut Query, markers: Vec<SyntaxMarkerEntry>) {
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

fn select_of(query: &mut Query) -> Result<&mut Select> {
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
fn self_reference(b: &mut Binder, factor: &TableFactor, name: &str) -> Result<Option<(String, Vec<String>, bool)>> {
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
fn no_join(factor: &TableFactor) -> bool {
    match factor {
        TableFactor::NestedJoin { table_with_joins: t, .. } => t.joins.is_empty() && no_join(&t.relation),
        _ => true,
    }
}

/// A name for a column of the rewrite's own, `*kind n*`, lengthened until no column in `taken` has it.
/// Short, so that truncation to `NAMEDATALEN` cannot make two of them equal.
fn own_name(kind: &str, n: usize, taken: &[String]) -> String {
    let mut name = format!("*{kind} {n}*");
    while taken.contains(&name) {
        name.push('*');
    }
    name
}

/// `SELECT items FROM (term) AS w(columns)`.
fn wrap(b: &mut Binder<'_>, items: &str, columns: &[String], term: SetExpr, template: &Query) -> Result<Query> {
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
