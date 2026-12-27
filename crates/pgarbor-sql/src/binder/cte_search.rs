//! `SEARCH` and `CYCLE` clauses of a recursive WITH item (PG `rewriteSearchCycle.c`, checks of
//! `analyzeCTE`). Both terms of the UNION gain the extra columns: each is wrapped as
//! `SELECT w.*, <new columns> FROM (term) AS w(columns)`, and the recursive term also passes the
//! previous row's columns out of its self reference.

use std::borrow::Cow;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeId;
use sqlparser::ast::{With,
    BinaryOperator, Cte, Distinct, Expr, Query, Select, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, TableFactor,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

use super::context::{Binder, ExprCtx};
use super::{coerce, expr, order};
use crate::ir::{BoundExpr, CycleClause, ExprKind, QueryBody, RangeEntry, RangeKind, SearchClause, SearchCycle};
use crate::parser::{unescape_marker_field, CTE_SEARCH_CYCLE_MARKER, QUANTIFIED_OPERATOR_MARKER};

/// Internal field name PG `rewriteSearchCycle.c` assigns to the depth counter of `SEARCH BREADTH FIRST`.
pub(super) const DEPTH_FIELD_NAME: &str = "*DEPTH*";
const DEPTH_SCRATCH_KEY: &str = "cte_search.depth_fields";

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
    let dialect = PostgreSqlDialect {};
    let parsed = Parser::new(&dialect).try_with_sql(sql).and_then(|mut p| p.parse_query());
    parsed.map(|q| *q).map_err(|_| PgError::unimplemented("SQL-01", "this form of SEARCH or CYCLE"))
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
/// The alias the recursive term knows the item by, and the names its column alias list gives the columns.
fn self_reference(b: &mut Binder, factor: &TableFactor, name: &str) -> Result<Option<(String, Vec<String>)>> {
    match factor {
        TableFactor::Table { name: table, alias, .. } => {
            let [part] = table.0.as_slice() else { return Ok(None) };
            if part.as_ident().is_none_or(|i| b.ident(i) != name) {
                return Ok(None);
            }
            Ok(Some(match alias {
                Some(a) => (b.ident(&a.name), a.columns.iter().map(|c| b.ident(&c.name)).collect()),
                None => (name.to_string(), Vec::new()),
            }))
        }
        TableFactor::NestedJoin { table_with_joins: twj, alias } => {
            let mut found = None;
            for inner in std::iter::once(&twj.relation).chain(twj.joins.iter().map(|j| &j.relation)) {
                if let Some(inner) = self_reference(b, inner, name)? {
                    found = Some(inner);
                }
            }
            match alias {
                // A column list would also rename the columns this rewrite adds to the reference.
                Some(a) if found.is_some() && !a.columns.is_empty() => Err(PgError::unimplemented(
                    "SQL-01",
                    "a column alias list on a join holding the recursive reference with SEARCH or CYCLE",
                )),
                Some(a) => Ok(found.map(|(_, columns)| (b.ident(&a.name), columns))),
                None => Ok(found),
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
        let position = self.position().unwrap_or(0);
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
        let Some((alias, renamed)) = alias else { return Err(not_at_top()) };
        // A wildcard over the self reference would also expand the added columns, so it is expanded
        // to the item's own columns first.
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
                SelectItem::Wildcard(_) => {
                    return Err(PgError::unimplemented("SQL-01", "SELECT * over a join with SEARCH or CYCLE"));
                }
                SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(n), _)
                    if n.0.last().and_then(|p| p.as_ident()).is_some_and(|i| b.ident(i) == alias) =>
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
}
