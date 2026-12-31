//! GROUP BY, HAVING validity, GROUPING SETS, the ungrouped-column check (SQL-20, sonnet).
//! PG references: `parse_clause.c` (`transformGroupClause`, `transformGroupClauseList`,
//! `transformGroupClauseExpr`, `transformGroupingSet`, `expand_grouping_sets`,
//! `findTargetlistEntrySQL92/99`), `parse_agg.c` (`parseCheckAggregates`, `check_ungrouped_columns`,
//! `check_ungrouped_columns_walker`, `finalize_grouping_exprs`).
//!
//! ## `bind_group_by(b, group_by, target_list)` -> [`crate::ir::GroupBy`]
//! `GroupByExpr::Expressions(exprs, modifiers)` (`ALL` is non-PG -> 42601; `WITH ROLLUP/CUBE/TOTALS`
//! modifiers MySQL -> 42601). Each grouping item is one of
//! * an integer literal `GROUP BY 2` -> ordinal into the target list (42P10 `GROUP BY position 5 is
//!   not in select list`, `diag::position_not_in_select_list`; positions of aggregates:
//!   42803 `aggregate functions are not allowed in GROUP BY`);
//! * a bare identifier that matches an OUTPUT column name AND is not an input column name -> that
//!   target entry (PG SQL92 rule: input column wins over output alias in GROUP BY, the opposite of
//!   ORDER BY); ambiguous output names -> 42702 `GROUP BY "x" is ambiguous` (`output_name_ambiguous`);
//! * a parenthesized list `(a, b)` -> its elements, each one of these forms;
//! * any expression: bound with `ExprCtx::group_by()` (no aggs/windows/SRFs), matched by structural
//!   equality against existing target entries (reuse index) else appended as a junk target entry.
//!
//! `GroupBy::exprs` are target-list indexes in first-appearance order, de-duplicated. A volatile
//! or SRF grouping expression is fine. Grouping on a type with no equality operator: 42883
//! `could not identify an equality operator for type X`.
//!
//! ### GROUPING SETS / ROLLUP / CUBE
//! `GROUPING SETS ((a,b),(a),())`, `ROLLUP (a,b)` = sets `(a,b),(a),()`, `CUBE (a,b)` = 4 sets;
//! nested/mixed items combine by cross product (`GROUP BY a, ROLLUP (b,c)`). Expand to explicit
//! `sets: Some(Vec<Vec<usize>>)` (indexes into `GroupBy::exprs`), de-duplicated, preserving the
//! order PG uses (`expand_grouping_sets`: ROLLUP descending prefixes, CUBE binary counting order).
//! A CUBE of more than 12 units: 54011 `CUBE is limited to 12 elements`. More than 4096 sets: 54001
//! `too many grouping sets present (maximum 4096)`. `GROUP BY ()` alone =
//! `exprs: [], sets: Some(vec![vec![]])`.
//!
//! ## `resolve_pending_groupings` (see `expr_agg`): rewrite `Grouping` nodes' `args` from indexes into
//! `QueryScope::pending_grouping` to indexes into `GroupBy::exprs`; argument not among the grouping
//! expressions -> 42P20 `arguments to GROUPING must be grouping expressions of the associated query level`.
//!
//! ## `check_grouping(b, parts)` (PG `parseCheckAggregates`)
//! Runs only if the block `has_aggs` OR has a GROUP BY clause OR has HAVING. Walk every expression of
//! the target list (non-junk AND junk entries that are not themselves grouping entries), HAVING and
//! window ORDER/PARTITION expressions; a `Column{levels_up: 0}` that is not (a) inside an `Aggref` of
//! level 0, (b) inside a sub-expression structurally equal to a grouping expression, (c) functionally
//! dependent on a grouped primary key of the same table (PG 9.1 rule: if every column of a table's
//! PRIMARY KEY is grouped, all columns of that table are allowed; needs `env.snapshot().primary_key`)
//! is an error 42803 `column "t.b" must appear in the GROUP BY clause or be used in an aggregate
//! function` (`diag::ungrouped_column(alias, column, pos)`, pos from `ColumnRef::pos`). Outer-level
//! columns (`levels_up > 0`) are never errors at this level. Inside a sub-select of a grouped query,
//! an ungrouped OUTER column reference is `subquery uses ungrouped column "t.b" from outer query`
//! (`ungrouped_column_in_subquery`). HAVING without GROUP BY and without aggregates: the query is
//! grouped (single group) and ungrouped columns in HAVING/targets are errors. For grouping sets, an
//! expression grouped in only some sets is still "grouped" for this check.
//! Windows on grouped queries: window PARTITION/ORDER BY expressions follow the same rule.
use crate::table_layout::SyntaxMarker;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeId;
use sqlparser::ast::{
    Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, GroupByExpr, GroupByWithModifier, ObjectNamePart, Value,
};
use sqlparser::tokenizer::Span;

use super::context::{Binder, ExprCtx};
use super::rule_walk::walk_expr;
use super::expr::bind_expr;
use super::scope::resolve_column;
use crate::diag::{self, ExprClause};
use crate::ir::{BoundExpr, ExprKind, GroupBy, GroupingItem, RangeEntry, TargetEntry, WindowDef};
#[cfg(test)]
use crate::ir::{BoundQuery, QueryBody};

#[path = "group_check.rs"]
mod check;
#[cfg(test)]
use check::system_attr_name;
use check::Checker;

/// PG `parseCheckAggregates` / `expand_grouping_sets` limit on the number of grouping sets.
const MAX_GROUPING_SETS: usize = 4096;
/// Largest CUBE argument count (PG `transformGroupingSet`); its 2^12 sets are [`MAX_GROUPING_SETS`].
const MAX_CUBE_UNITS: usize = 12;

/// Bind the GROUP BY clause (module docs); may append junk entries to `target_list`.
pub fn bind_group_by(b: &mut Binder, group_by: &GroupByExpr, target_list: &mut Vec<TargetEntry>) -> Result<GroupBy> {
    let items = match group_by {
        // `GROUP BY ALL` is DuckDB/Snowflake syntax; PostgreSQL rejects it at the ALL keyword.
        GroupByExpr::All(_) => return Err(diag::syntax_error_near("ALL", None)),
        GroupByExpr::Expressions(exprs, modifiers) => {
            // `WITH ROLLUP|CUBE|TOTALS` (MySQL/ClickHouse) and the trailing GROUPING SETS modifier are
            // not PostgreSQL grammar.
            if let Some(modifier) = modifiers.first() {
                let token = match modifier {
                    GroupByWithModifier::GroupingSets(_) => "GROUPING",
                    GroupByWithModifier::Rollup | GroupByWithModifier::Cube | GroupByWithModifier::Totals => "WITH",
                };
                return Err(diag::syntax_error_near(token, None));
            }
            exprs
        }
    };
    let (distinct, items) = match items.split_first() {
        Some((Expr::Identifier(first), rest)) if b.syntax_marker(first.span) == Some(&SyntaxMarker::GroupDistinct) => (true, rest),
        _ => (false, items.as_slice()),
    };

    let mut exprs: Vec<usize> = Vec::new();
    let mut has_sets = false;
    let mut alternatives: Vec<Vec<Vec<usize>>> = Vec::with_capacity(items.len());
    let mut written = Vec::with_capacity(items.len());
    for item in items {
        has_sets |= match item {
            Expr::GroupingSets(_) | Expr::Rollup(_) | Expr::Cube(_) => true,
            Expr::Tuple(members) => members.is_empty(),
            _ => false,
        };
        alternatives.push(grouping_item(b, target_list, &mut exprs, item, &mut written)?);
    }

    // Plain `GROUP BY a, b` is one grouping set holding every item; any grouping-set construct (or
    // an empty `()` item) makes the clause a list of explicit sets.
    if !has_sets {
        return Ok(GroupBy { exprs, distinct, ..GroupBy::default() });
    }
    let mut sets = product(alternatives)?;
    if distinct {
        let mut seen = std::collections::HashSet::new();
        sets.retain(|set| {
            let mut members = set.clone();
            members.sort_unstable();
            seen.insert(members)
        });
    }
    // One set that holds every key is a plain GROUP BY (PG `parseCheckAggregates`).
    if sets.len() == 1 && !exprs.is_empty() {
        return Ok(GroupBy { exprs, distinct, ..GroupBy::default() });
    }
    Ok(GroupBy { exprs, sets: Some(sets), written, distinct })
}

/// Rewrite `Grouping` nodes (module docs). Operates on the target list (with the ORDER BY expressions),
/// HAVING and the window keys of the block (the caller passes mutable references to all of them).
pub fn resolve_pending_groupings(
    b: &mut Binder,
    group: &GroupBy,
    target_list: &mut [TargetEntry],
    having: Option<&mut BoundExpr>,
    windows: &mut [WindowDef],
) -> Result<()> {
    let pending: Vec<BoundExpr> = b.scope()?.pending_grouping.clone();
    let positions: Vec<Option<u32>> = b.scope()?.pending_grouping_pos.clone();
    if pending.is_empty() {
        return Ok(());
    }
    // For each GROUPING argument (index into `pending`), its position among `group.exprs`.
    let map: Vec<Option<usize>> = {
        let mut grouped: Vec<&BoundExpr> = Vec::with_capacity(group.exprs.len());
        for &ti in &group.exprs {
            let entry = target_list.get(ti).ok_or_else(|| PgError::internal("GROUP BY index out of range"))?;
            grouped.push(&entry.expr);
        }
        pending.iter().map(|p| grouped.iter().position(|g| *g == p)).collect()
    };
    for entry in target_list.iter_mut() {
        resolve_grouping_node(&mut entry.expr, &map, &positions)?;
    }
    if let Some(having) = having {
        resolve_grouping_node(having, &map, &positions)?;
    }
    for w in windows {
        for e in w.partition_by.iter_mut().chain(w.order_by.iter_mut().map(|k| &mut k.expr)) {
            resolve_grouping_node(e, &map, &positions)?;
        }
    }
    Ok(())
}

/// The 42803 ungrouped-column check (module docs). `order_exprs` are the expressions of ORDER BY keys
/// that are NOT target entries (none after junk entries were added: pass `&[]`), `windows` the block's
/// window definitions.
pub fn check_grouping(
    b: &mut Binder,
    group: &GroupBy,
    target_list: &[TargetEntry],
    having: Option<&BoundExpr>,
    windows: &[WindowDef],
    has_aggs: bool,
) -> Result<()> {
    if !(has_aggs || group.sets.is_some() || !group.exprs.is_empty() || having.is_some()) {
        return Ok(());
    }
    let env: &CatalogEnv = b.env;
    let rtable: &[RangeEntry] = &b.scope()?.range_table;

    let mut group_exprs: Vec<&BoundExpr> = Vec::with_capacity(group.exprs.len());
    for &ti in &group.exprs {
        let entry = target_list.get(ti).ok_or_else(|| PgError::internal("GROUP BY index out of range"))?;
        group_exprs.push(&entry.expr);
    }

    // Functional dependency only counts columns grouped in EVERY grouping set (PG `groupClauseCommonVars`).
    let common_positions: Vec<usize> = match &group.sets {
        None => (0..group.exprs.len()).collect(),
        Some(sets) => match sets.split_first() {
            None => Vec::new(),
            Some((first, rest)) => first.iter().copied().filter(|p| rest.iter().all(|s| s.contains(p))).collect(),
        },
    };
    let mut common_cols: Vec<(u32, i16)> = Vec::new();
    for p in common_positions {
        if let Some(&ti) = group.exprs.get(p)
            && let Some(TargetEntry { expr: BoundExpr { kind: ExprKind::Column(c), .. }, .. }) = target_list.get(ti)
                && c.levels_up == 0 {
                    common_cols.push((c.rt_index, c.attnum));
                }
    }

    let mut checker = Checker { env, rtable, group_exprs, common_cols, fd_proven: Vec::new(), pk_deps: Vec::new(), in_direct_args: false };
    for entry in target_list {
        checker.expr(&entry.expr, 0)?;
    }
    if let Some(having) = having {
        checker.expr(having, 0)?;
    }
    let result = checker.windows(windows, 0);
    let pk_deps = std::mem::take(&mut checker.pk_deps);
    result?;
    // Only the statement's own references are recorded: a view expanded into another view's definition
    // is reached through that view's dependency, as with relations (from.rs).
    if b.expanding_views.is_empty() {
        for dep in pk_deps {
            if !b.deps.contains(&dep) {
                b.deps.push(dep);
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// GROUP BY items
// ------------------------------------------------------------------------------------------------

/// One top-level GROUP BY item as its list of alternative grouping sets (positions in `exprs`).
/// A plain expression yields one set holding just that expression. `written` receives the item as it stands.
fn grouping_item(
    b: &mut Binder,
    tl: &mut Vec<TargetEntry>,
    exprs: &mut Vec<usize>,
    item: &Expr,
    written: &mut Vec<GroupingItem>,
) -> Result<Vec<Vec<usize>>> {
    match item {
        Expr::GroupingSets(sets) => {
            let mut alternatives: Vec<Vec<usize>> = Vec::new();
            let mut elements = Vec::with_capacity(sets.len());
            for set in sets {
                alternatives.extend(grouping_set_alternatives(b, tl, exprs, set, &mut elements)?);
            }
            written.push(GroupingItem::Sets(elements));
            Ok(alternatives)
        }
        Expr::Rollup(units) => {
            let units = unit_members(b, tl, exprs, units)?;
            let sets = rollup_alternatives(&units);
            written.push(GroupingItem::Rollup(units));
            Ok(sets)
        }
        Expr::Cube(units) => {
            let first = units.iter().flatten().next().and_then(|e| b.pos(e));
            let units = unit_members(b, tl, exprs, units)?;
            if units.len() > MAX_CUBE_UNITS {
                let err = PgError::new(SqlState(*b"54011"), "CUBE is limited to 12 elements");
                return Err(diag::with_position(err, cube_keyword(b, first)));
            }
            let sets = cube_alternatives(&units);
            written.push(GroupingItem::Cube(units));
            Ok(sets)
        }
        // `()` is the empty set, a parenthesized list several expressions.
        other => {
            let members = group_members(b, tl, exprs, std::slice::from_ref(other))?;
            // A key that stands alone twice is written once.
            let seen = |k: &usize| written.iter().any(|w| matches!(w, GroupingItem::Keys(keys) if keys.contains(k)));
            let new: Vec<usize> = members.iter().copied().filter(|k| !seen(k)).collect();
            if !new.is_empty() {
                written.push(GroupingItem::Keys(new));
            }
            Ok(vec![members])
        }
    }
}

/// The grouping expressions of `list`, each once. A parenthesized list stands for its elements, to any
/// depth (PG `flatten_grouping_sets` on an implicit `RowExpr`); only `ROW(a, b)` is one row value.
fn group_members(b: &mut Binder, tl: &mut Vec<TargetEntry>, exprs: &mut Vec<usize>, list: &[Expr]) -> Result<Vec<usize>> {
    let mut members: Vec<usize> = Vec::new();
    for e in list {
        let mut inner = e;
        while let Expr::Nested(e) = inner {
            inner = e;
        }
        let found = match inner {
            Expr::Tuple(elements) => group_members(b, tl, exprs, elements)?,
            _ => vec![group_member(b, tl, exprs, inner)?],
        };
        for k in found {
            if !members.contains(&k) {
                members.push(k);
            }
        }
    }
    Ok(members)
}

/// `CUBE (..)` or `ROLLUP (..)` as an element of GROUPING SETS, which the parser reads as a function call.
fn nested_cube_or_rollup(f: &Function) -> Option<Expr> {
    let [ObjectNamePart::Identifier(name)] = f.name.0.as_slice() else { return None };
    let FunctionArguments::List(list) = &f.args else { return None };
    let kind = match name.value.to_ascii_lowercase().as_str() {
        "cube" => Expr::Cube,
        "rollup" => Expr::Rollup,
        _ => return None,
    };
    let plain = name.quote_style.is_none() && list.clauses.is_empty() && list.duplicate_treatment.is_none();
    if !plain || f.over.is_some() || f.filter.is_some() || !f.within_group.is_empty() {
        return None;
    }
    let unit = |arg: &FunctionArg| match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(vec![e.clone()]),
        _ => None,
    };
    list.args.iter().map(unit).collect::<Option<Vec<_>>>().map(kind)
}

/// One element of a GROUPING SETS list: a nested construct contributes its own alternatives, anything
/// else is a single set (`()` gives the empty set).
fn grouping_set_alternatives(
    b: &mut Binder,
    tl: &mut Vec<TargetEntry>,
    exprs: &mut Vec<usize>,
    set: &[Expr],
    written: &mut Vec<GroupingItem>,
) -> Result<Vec<Vec<usize>>> {
    if let [Expr::Function(f)] = set
        && let Some(nested) = nested_cube_or_rollup(f) {
            if matches!(&nested, Expr::Cube(units) | Expr::Rollup(units) if units.is_empty()) {
                let start = b.pos(f).unwrap_or(1);
                let close = b.src.text().chars().skip((start as usize).saturating_sub(1)).position(|c| c == ')');
                let pos = close.and_then(|n| u32::try_from(n).ok()).map(|n| start + n);
                return Err(PgError::syntax("syntax error at or near \")\"", pos));
            }
            return grouping_item(b, tl, exprs, &nested, written);
        }
    let members = group_members(b, tl, exprs, set)?;
    written.push(GroupingItem::Keys(members.clone()));
    Ok(vec![members])
}

/// The units of a ROLLUP / CUBE: each unit is one expression or a parenthesized list, as positions.
fn unit_members(b: &mut Binder, tl: &mut Vec<TargetEntry>, exprs: &mut Vec<usize>, units: &[Vec<Expr>]) -> Result<Vec<Vec<usize>>> {
    units.iter().map(|unit| group_members(b, tl, exprs, unit)).collect()
}

/// Resolve one grouping expression to its position in `GroupBy::exprs` (module docs: ordinal, output
/// name, or expression), appending a new position when needed.
fn group_member(b: &mut Binder, tl: &mut Vec<TargetEntry>, exprs: &mut Vec<usize>, e: &Expr) -> Result<usize> {
    let pos = b.pos(e);
    let target = if let Some((n, span)) = int_literal(e) {
        let span_pos = b.pos_span(span);
        ordinal_target(b, tl.as_slice(), n, span_pos)?
    } else if let Some(i) = output_name_target(b, tl.as_slice(), e, pos)? {
        i
    } else {
        let bound = bind_expr(b, e, ExprCtx::group_by())?;
        match tl.iter().position(|t| t.expr == bound) {
            Some(i) => i,
            None => {
                tl.push(TargetEntry { expr: bound, name: "?column?".to_string(), junk: true, origin: None });
                tl.len() - 1
            }
        }
    };
    let ty = tl
        .get(target)
        .map(|t| t.expr.ty)
        .ok_or_else(|| PgError::internal("GROUP BY target index out of range"))?;
    add_group_index(b, exprs, target, ty, pos)
}

/// Position in `exprs` of target entry `target`, appended (after the equality check) if new.
fn add_group_index(b: &mut Binder, exprs: &mut Vec<usize>, target: usize, ty: TypeId, pos: Option<u32>) -> Result<usize> {
    if let Some(k) = exprs.iter().position(|&x| x == target) {
        return Ok(k);
    }
    // Grouping needs an equality operator for the type (42883), an extension's included.
    super::order::require_equality_op(b, ty, pos)?;
    exprs.push(target);
    Ok(exprs.len() - 1)
}

/// `GROUP BY <integer literal>`: the literal, when it fits in int4 (PG `Integer` node), as an ordinal.
fn int_literal(e: &Expr) -> Option<(i32, Span)> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(text, _) => text.parse::<i32>().ok().map(|n| (n, v.span)),
            _ => None,
        },
        _ => None,
    }
}

/// Target entry of the `n`-th select-list item (1-based, junk entries skipped).
fn ordinal_target(b: &mut Binder, tl: &[TargetEntry], n: i32, pos: Option<u32>) -> Result<usize> {
    let found = if n >= 1 {
        tl.iter().enumerate().filter(|(_, t)| !t.junk).nth((n - 1) as usize).map(|(i, _)| i)
    } else {
        None
    };
    match found {
        Some(i) => {
            check_group_target(b, tl, i, pos)?;
            Ok(i)
        }
        None => Err(diag::position_not_in_select_list("GROUP BY", i64::from(n), pos)),
    }
}

/// SQL92 output-name rule: a bare identifier that is not an input column names a select-list item.
/// Several different items with that name -> 42702.
fn output_name_target(b: &mut Binder, tl: &[TargetEntry], e: &Expr, pos: Option<u32>) -> Result<Option<usize>> {
    let id = match e {
        Expr::Identifier(id) => id,
        _ => return Ok(None),
    };
    let name = b.ident(id);
    if resolve_column(b, &[], &name, pos, false)?.is_some() {
        return Ok(None);
    }
    let mut found: Option<usize> = None;
    for (i, t) in tl.iter().enumerate() {
        if t.junk || t.name != name {
            continue;
        }
        match found {
            None => found = Some(i),
            Some(j) => {
                if tl[j].expr != t.expr {
                    return Err(diag::output_name_ambiguous("GROUP BY", &name, pos));
                }
            }
        }
    }
    if let Some(i) = found {
        check_group_target(b, tl, i, pos)?;
    }
    Ok(found)
}

/// A select-list item used by ordinal / output-name grouping must not contain aggregates or windows
/// (the expression form gets the same errors from `bind_expr` with `ExprCtx::group_by()`). The error points at
/// the call.
fn check_group_target(b: &mut Binder, tl: &[TargetEntry], i: usize, pos: Option<u32>) -> Result<()> {
    let e = &tl[i].expr;
    let [agg_pos, window_pos] = b.scope_mut()?.target_calls.get(i).copied().unwrap_or_default();
    if e.contains_local_agg() {
        return Err(diag::agg_not_allowed(ExprClause::GroupBy, agg_pos.or(pos)));
    }
    if e.contains_window() {
        return Err(diag::window_not_allowed(ExprClause::GroupBy, window_pos.or(pos)));
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// Set expansion (pure)
// ------------------------------------------------------------------------------------------------

/// ROLLUP over `units`: every prefix from the full list down to the empty set (PG `GROUPING_SET_ROLLUP`).
fn rollup_alternatives(units: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(units.len() + 1);
    for n in (1..=units.len()).rev() {
        out.push(units[..n].iter().flatten().copied().collect());
    }
    out.push(Vec::new());
    out
}

/// Position of the word `CUBE` before its first unit, which the parser does not keep.
fn cube_keyword(b: &Binder, first_unit: Option<u32>) -> Option<u32> {
    let before: String = b.src.text().chars().take((first_unit? as usize).saturating_sub(1)).collect();
    let at = before.to_ascii_lowercase().rfind("cube")?;
    u32::try_from(before[..at].chars().count() + 1).ok()
}

/// CUBE over `units`: all subsets in binary counting order (unit `j` is bit `j`).
fn cube_alternatives(units: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(1usize << units.len());
    for mask in 0..(1usize << units.len()) {
        let mut set: Vec<usize> = Vec::new();
        for (j, unit) in units.iter().enumerate() {
            if mask & (1usize << j) != 0 {
                set.extend(unit.iter().copied());
            }
        }
        out.push(set);
    }
    out
}

/// Cartesian product of the items' alternatives: later items vary fastest, and each combined set keeps
/// its first occurrence of every position (PG `expand_grouping_sets`). Sets are never merged or dropped,
/// so the number of sets is the product of the alternative counts.
fn product(items: Vec<Vec<Vec<usize>>>) -> Result<Vec<Vec<usize>>> {
    let mut result: Vec<Vec<usize>> = vec![Vec::new()];
    for alternatives in items {
        if result.len().saturating_mul(alternatives.len()) > MAX_GROUPING_SETS {
            return Err(too_many_sets());
        }
        let mut next: Vec<Vec<usize>> = Vec::new();
        for left in &result {
            for right in &alternatives {
                let mut set = left.clone();
                for &x in right {
                    if !set.contains(&x) {
                        set.push(x);
                    }
                }
                next.push(set);
            }
        }
        result = next;
    }
    Ok(result)
}

fn too_many_sets() -> PgError {
    PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "too many grouping sets present (maximum 4096)")
}

// ------------------------------------------------------------------------------------------------
// GROUPING() resolution
// ------------------------------------------------------------------------------------------------

fn resolve_grouping_node(e: &mut BoundExpr, map: &[Option<usize>], positions: &[Option<u32>]) -> Result<()> {
    // A sub-select can hold a `GROUPING` of this level.
    walk_expr(e, 0, &mut |e, depth| {
        let ExprKind::Grouping(grouping) = &mut e.kind else { return Ok(false) };
        if grouping.levels_up != depth {
            return Ok(false);
        }
        for arg in grouping.args.iter_mut() {
            let mapped = map.get(*arg).ok_or_else(|| PgError::internal("GROUPING argument index out of range"))?;
            *arg = mapped.ok_or_else(|| grouping_argument_error(positions.get(*arg).copied().flatten()))?;
        }
        Ok(true)
    })
}

/// PG `finalize_grouping_exprs` raises this with ERRCODE_GROUPING_ERROR (42803), see the module docs.
fn grouping_argument_error(pos: Option<u32>) -> PgError {
    let err = PgError::new(
        SqlState::GROUPING_ERROR,
        "arguments to GROUPING must be grouping expressions of the associated query level",
    );
    match pos {
        Some(p) => err.with_position(p),
        None => err,
    }
}

#[cfg(test)]
#[path = "group_tests.rs"]
mod tests;
