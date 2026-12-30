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
use crate::parser::{unescape_marker_field, Parsed, CTE_SEARCH_CYCLE_MARKER, QUANTIFIED_OPERATOR_MARKER};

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
        let mut query = parse_query(&format!("SELECT {}, {}", self.to, self.default))?;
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

fn parse_query(sql: &str) -> Result<Query> {
    let parsed = crate::parser::parse_one(sql).map_err(|mut e| { e.position = None; e })?;
    match parsed.parsed {
        Parsed::Ast(stmt) => match *stmt {
            Statement::Query(q) => Ok(*q),
            _ => Err(malformed()),
        },
        Parsed::Extra(_) => Err(malformed()),
    }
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
fn wrap(items: &str, columns: &[String], term: SetExpr, template: &Query) -> Result<Query> {
    let list = columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ");
    let mut outer = parse_query(&format!("SELECT {items} FROM (SELECT 1) AS \"*w*\"({list})"))?;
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
pub(super) fn fold(with: &With) -> Cow<'_, With> {
    if !with.cte_tables.iter().any(is_placeholder) {
        return Cow::Borrowed(with);
    }
    let mut folded = with.clone();
    folded.cte_tables.clear();
    for cte in &with.cte_tables {
        match folded.cte_tables.last_mut() {
            Some(owner) if is_placeholder(cte) => owner.from = Some(cte.alias.name.clone()),
            _ => folded.cte_tables.push(cte.clone()),
        }
    }
    Cow::Owned(folded)
}

/// Whether the item only carries the `SEARCH` / `CYCLE` clauses of the one before it.
pub(super) fn is_placeholder(cte: &Cte) -> bool {
    cte.alias.name.value.starts_with(CTE_SEARCH_CYCLE_MARKER)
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
    pub(super) fn of(cte: &Cte) -> Result<Option<Clauses>> {
        let Some(marked) = cte.from.as_ref().and_then(|f| f.value.strip_prefix(CTE_SEARCH_CYCLE_MARKER)) else {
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
        let self_columns = || -> Result<Vec<SelectItem>> {
            let visible = renamed.iter().chain(columns.iter().skip(renamed.len()));
            let list = visible.map(|c| format!("{}.{}", quote(&alias), quote(c))).collect::<Vec<_>>();
            let mut q = parse_query(&format!("SELECT {}", list.join(", ")))?;
            Ok(std::mem::take(&mut select_of(&mut q)?.projection))
        };
        let single_self = matches!(select.from.as_slice(), [t] if t.joins.is_empty() && no_join(&t.relation));
        let mut projection = Vec::with_capacity(select.projection.len());
        for item in std::mem::take(&mut select.projection) {
            match &item {
                SelectItem::Wildcard(_) if single_self => projection.extend(self_columns()?),
                SelectItem::Wildcard(_) => projection.push(item),
                SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(n), _)
                    if !from_join && n.0.last().and_then(|p| p.as_ident()).is_some_and(|i| b.ident(i) == alias) =>
                {
                    projection.extend(self_columns()?)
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
            // `{key} OPERATOR(pg_catalog.=) ANY({prev})`, in the marked form the statement parser gives
            // it: sqlparser alone cannot read a qualified operator before ANY.
            let seen = format!("{key} ~ ANY((\"{QUANTIFIED_OPERATOR_MARKER}pg_catalog.=\", {prev}))");
            right_items.push(format!("CASE WHEN {seen} THEN {to} ELSE {default} END AS {mark}"));
            right_items.push(format!("pg_catalog.array_cat({prev}, ARRAY[{key}]) AS {path}"));
            stop = Some(format!("SELECT {}.{mark} OPERATOR(pg_catalog.<>) {to}", quote(&alias)));
        }
        inner_columns.extend(hidden);
        // DISTINCT must not compare the previous values: PG adds them as columns outside its keys. Make
        // the keys the term's own columns.
        if matches!(select.distinct, Some(Distinct::Distinct)) {
            let keys = (1..=columns.len()).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
            let mut q = parse_query(&format!("SELECT DISTINCT ON ({keys}) 1"))?;
            select.distinct = select_of(&mut q)?.distinct.take();
        }
        for sql in previous {
            let mut q = parse_query(&sql)?;
            select.projection.append(&mut select_of(&mut q)?.projection);
        }
        if let Some(sql) = stop {
            let mut q = parse_query(&sql)?;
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
        let new_left = wrap(&left_items.join(", "), columns, (*left.body).clone(), left)?;
        let new_right = wrap(&visible.join(", "), &inner_columns, SetExpr::Select(select), left)?;
        Ok((new_left, *new_right.body))
    }
}

#[cfg(test)]
#[path = "cte_search_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
    use crate::ir::{BoundStatement, CteBody, QueryBody};
    use pgarbor_types::context::IoConfig;

    struct DummyNamer;
    impl ColumnNamer for DummyNamer {
        fn column(&self, c: &crate::ir::ColumnRef) -> Option<String> {
            Some(format!("r{}_c{}", c.rt_index, c.attnum))
        }
        fn input_ref(&self, i: u32) -> Option<String> {
            Some(format!("in{i}"))
        }
        fn outer_ref(&self, o: &crate::ir::OuterRef) -> Option<String> {
            Some(format!("out{}_{}", o.levels_up, o.index))
        }
        fn subplan(&self, id: u32) -> Option<String> {
            Some(format!("(SubPlan {})", id + 1))
        }
    }

    #[test]
    fn breadth_first_binds_int8inc_depth_field_select() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let raw = crate::parse_one(
            "with recursive test as (select 1 as x union all select x + 1 from test) search breadth first by x set y select * from test limit 5",
        )?;
        let BoundStatement::Query(query) = crate::bind(&raw, &ctx)?.statement else {
            panic!("expected query");
        };
        let CteBody::Query(cte_q) = &query.ctes[0].body else {
            panic!("expected query CTE");
        };
        let QueryBody::SetOp(so) = &cte_q.body else {
            panic!("expected setop");
        };
        let QueryBody::Select(right_sel) = &so.right.body else {
            panic!("expected select");
        };
        let seq_expr = &right_sel.target_list[1].expr;
        let namer = DummyNamer;
        let dctx = DeparseCtx {
            env: &env,
            catalog: &env,
            namer: &namer,
            opts: DeparseOptions { explain: true, ..DeparseOptions::default() },
            io: &ctx.io_config,
        };
        let text = crate::deparse::expr::deparse_expr(&dctx, seq_expr)?;
        assert!(text.contains("int8inc(") && text.contains(".\"*DEPTH*\""), "got: {text}");
        assert!(!text.contains("split_part") && !text.contains("ltrim"), "got: {text}");
        // Verify "*DEPTH*" is NOT exposed to the outer query.
        let bad = crate::parse_one(
            "with recursive test as (select 1 as x union all select x + 1 from test) search breadth first by x set y select (y).\"*DEPTH*\" from test",
        )?;
        assert!(crate::bind(&bad, &ctx).is_err());
        Ok(())
    }

    #[test]
    fn select_star_over_join_with_search_and_cycle() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::testing;
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |txn| {
            let mk = |name: &str, cols: Vec<ColumnSpec>| CreateTableSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: name.into(), owner: 10, kind: RelKind::Table, persistence: Persistence::Permanent,
                columns: cols, constraints: Vec::new(), options: Vec::new(), if_not_exists: false,
                inherits: Vec::new(), extra: Default::default(),
            };
            txn.create_table(&mk("g0", vec![]))?;
            txn.create_table(&mk("g2", vec![ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("k", TypeId::INT4)]))?;
            txn.create_table(&mk("gseq", vec![
                ColumnSpec::new("x", TypeId::INT4), ColumnSpec::new("y", TypeId::INT4),
                ColumnSpec::new("seq", TypeId::of(pgarbor_types::oids::INT4_ARRAY)),
            ]))?;
            Ok(())
        })?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bind_cols = |sql: &str| -> Result<Vec<String>> {
            let raw = crate::parse_one(sql)?;
            let BoundStatement::Query(q) = crate::bind(&raw, &ctx)?.statement else { panic!("expected query") };
            Ok(q.output.into_iter().map(|c| c.name).collect())
        };
        let assert_err = |sql: &str, code: &str, needle: &str| {
            let err = bind_cols(sql).expect_err(sql);
            assert_eq!(err.sqlstate.code(), code, "{sql}: {err:?}");
            assert!(err.message.contains(needle), "{sql}: got {:?}", err.message);
        };
        let search = "SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t";
        let cycle = "CYCLE x SET is_cycle USING path SELECT * FROM t";
        for (clause, expected) in [
            (search, vec!["x", "y", "seq"]),
            (cycle, vec!["x", "y", "is_cycle", "path"]),
        ] {
            for body in [
                "SELECT 1, 2 UNION ALL SELECT * FROM t CROSS JOIN g0",
                "SELECT 1, 2 UNION ALL SELECT * FROM (t CROSS JOIN g0) AS j",
                "SELECT 1, 2 UNION ALL SELECT * FROM t AS t2(a, b) CROSS JOIN g0",
                "SELECT 1, 2 UNION ALL SELECT * FROM (SELECT 1 AS x, 2 AS y) s NATURAL JOIN t WHERE false",
            ] {
                assert_eq!(bind_cols(&format!("WITH RECURSIVE t(x, y) AS ({body}) {clause}"))?, expected, "{body} / {clause}");
            }
            for body in [
                "SELECT 1, 10 UNION ALL SELECT * FROM t JOIN g2 USING (x, k) WHERE false",
                "SELECT 1, 10 UNION ALL SELECT * FROM t NATURAL JOIN g2 WHERE false",
            ] {
                let mut exp = expected.clone();
                exp[1] = "k";
                assert_eq!(bind_cols(&format!("WITH RECURSIVE t(x, k) AS ({body}) {clause}"))?, exp, "{body} / {clause}");
            }
            assert_err(&format!("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t AS t2(a, b, c) CROSS JOIN g0) {clause}"), "42P10", "table \"t2\" has 2 columns available but 3 columns specified");
            assert_err(&format!("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t JOIN g2 ON t.x = g2.x) {clause}"), "42601", "each UNION query must have the same number of columns");
            assert_err(&format!("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT *, 3 FROM t CROSS JOIN g0) {clause}"), "42601", "each UNION query must have the same number of columns");
        }
        // Aliased join preserves explicit j.seq / j.is_cycle lookup while hiding it from *.
        assert_eq!(bind_cols("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT j.x, j.y FROM (t CROSS JOIN g0) AS j WHERE j.seq IS NOT NULL) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t")?, vec!["x", "y", "seq"]);
        // NATURAL/USING collision semantics match PG 18.7: added columns participate, merged keeps chosen side's hidden flag (if uncoerced).
        assert_eq!(bind_cols("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t NATURAL JOIN (SELECT false AS is_cycle, 1 AS x, 2 AS y) s WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t")?, vec!["x", "y", "is_cycle", "path"]);
        assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM (SELECT 1 AS x, 2 AS y, false AS is_cycle) s NATURAL JOIN t WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t", "42601", "each UNION query must have the same number of columns");
        assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t NATURAL JOIN gseq WHERE false) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t", "42883", "operator does not exist");
        assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT x, y FROM t CROSS JOIN (SELECT 1 AS seq) s WHERE seq = 1) SEARCH DEPTH FIRST BY x SET seq SELECT * FROM t", "42702", "ambiguous");
        assert_err("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM t INNER JOIN (SELECT 1 AS x, 2 AS y, 0::bigint AS is_cycle) s USING (x, y, is_cycle) WHERE false) CYCLE x SET is_cycle TO 1 DEFAULT 0 USING path SELECT * FROM t", "42601", "each UNION query must have the same number of columns");
        assert_eq!(bind_cols("WITH RECURSIVE t(x, y) AS (SELECT 1, 2 UNION ALL SELECT * FROM (SELECT 1 AS x, 2 AS y, false AS is_cycle) s RIGHT JOIN t USING (x, y, is_cycle) WHERE false) CYCLE x SET is_cycle USING path SELECT * FROM t")?, vec!["x", "y", "is_cycle", "path"]);
        Ok(())
    }
}
