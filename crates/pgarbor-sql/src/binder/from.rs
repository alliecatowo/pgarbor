//! FROM clause items: relations, views, sub-selects, table functions, VALUES (SQL-17).
//! PG references: `parse_clause.c` (`transformFromClause`, `transformFromClauseItem`,
//! `transformTableEntry`, `transformRangeSubselect`, `transformRangeFunction`,
//! `transformRangeTableFunc`), `parse_relation.c` (`addRangeTableEntry*`, `buildNSItemFromLists`,
//! `chooseScalarFunctionAlias`, `addRangeTableEntryForFunction`), `rewriteHandler.c`
//! (`ApplyRetrieveRule`: views are expanded by re-parsing their stored definition).
//!
//! `bind_from_clause(b, from)` processes `Vec<TableWithJoins>` (comma-separated items, each a
//! `relation` plus `joins`). For each item: `bind_table_factor` for the relation, then
//! `join::bind_join` for every join in order. Items are cross-joined implicitly (they become
//! separate entries of `BoundSelect::from`). The namespace is reset so that items of the SAME FROM
//! list do not see each other except through LATERAL (`NsItem::lateral_ok`).
//!
//! ## Table factors (sqlparser `TableFactor`)
//! * `Table { name, alias, args: None, with_hints, version, partitions, with_ordinality, sample, .. }`
//!   - resolution order: unqualified name -> CTE (`cte::find_cte`) first, then catalog relation via
//!     `env.resolve_relation(schema, name)` (42P01 `relation "x" does not exist`, position = name);
//!   - the catalog `Relation`: table/matview/sequence/virtual -> `RangeKind::Relation` (columns from
//!     `Relation::columns`, dropped ones flagged); `RelKind::View` -> expand: `parser::parse_one(view
//!     .query.sql)` + `select::bind_subselect` with the view's column names as aliases, produce
//!     `RangeKind::Subquery` (guard recursion with `Binder::expanding_views`, 42P17 `infinite recursion detected in rules for relation "v"`);
//!     composite type/index/foreign table as FROM item -> 42809 `"x" is not a table or view`?
//!     (PG: `cannot select from index "i"`? -> use 42809 `"i" is an index`);
//!   - `ONLY t` sets `only`; `t*` fine; `TABLESAMPLE` -> 0A000; `WITH (hint)`, `VERSION`, `PARTITION (..)`
//!     (MySQL), `INDEXED BY`: 42601;
//!   - alias: `AS a` / `a` plus optional column alias list `a(c1, c2)` (fewer aliases than columns is
//!     fine, more -> 42P10 `table "t" has 2 columns available but 3 columns specified`,
//!     `diag::too_many_column_aliases`); alias folding via `Binder::ident`. No alias -> relation
//!     name is the qualifier (unqualified; `schema.t` can still be referenced as `schema.t.col`).
//!   - `AccessNeeded.select = true` for the entry (columns added as referenced).
//! * `Table { args: Some(..) }` / `Function { lateral, name, args, alias, with_ordinality }` = table
//!   function: each function expression is bound with `ExprCtx::function_in_from()`; allowed
//!   LATERAL references to earlier FROM items (implicitly lateral). Result columns: scalar SRF ->
//!   one column named after the alias, else the function name (`generate_series`), type = return
//!   type; composite/OUT-parameter functions (`BuiltinProc::out_columns`) -> their columns;
//!   `AS t(a int, b text)` column definition lists (sqlparser: alias columns carry `data_type`)
//!   for `record`-returning functions; `WITH ORDINALITY` adds a trailing `ordinality bigint` column;
//!   `ROWS FROM (f(), g())` = `TableFactor::TableFunction`? (check 0.63: multi-function); a non-set
//!   function in FROM is allowed (one row). Builtin examples: `generate_series(1,3)`,
//!   `generate_series(ts, ts, interval)`, `unnest(array[1,2])`, `unnest(a, b)` (multi-array form),
//!   `jsonb_array_elements`, `jsonb_each` (key,value), `regexp_matches`, `string_to_table`.
//!   Aggregate or window function in FROM: 42809? (`aggregate functions are not allowed in FROM clause
//!   of their own query level` 42803).
//! * `UNNEST { alias, array_exprs, with_offset, with_ordinality }` -> same as `unnest(..)` function.
//! * `Derived { lateral, subquery, alias }` -> `select::bind_subselect`; `RangeKind::Subquery`;
//!   alias REQUIRED in PG < 16, optional in PG 16+: no alias gets the generated name `unnamed_subquery`
//!   (which cannot be referenced); duplicate output names allowed. `LATERAL` lets the sub-select reference
//!   earlier items (`lateral_ok`); non-lateral subqueries see only OUTER scopes.
//! * `Values` as `Derived` with `SetExpr::Values` -> `values::bind_values_body`, `RangeKind::Values`,
//!   columns `column1, column2, ...` unless aliased; alias `*VALUES*` when absent.
//! * `NestedJoin { table_with_joins, alias }` -> bind the inner joins (parenthesized join); alias on a
//!   nested join names the joined row (rare; support without alias, 0A000 with alias).
//! * `JsonTable`, `OpenJsonTable`, `Pivot`, `Unpivot`, `TableFunction` (non-PG), `XmlTable`,
//!   `SemanticView`, `MatchRecognize`, `Unnest` with offset: 0A000/42601 naming the construct.
//!
//! ## Helpers
//! [`relation_range_entry`] builds the `RangeEntry` for a catalog relation (also used by DML
//! targets and `INSERT ... ON CONFLICT excluded`). [`apply_column_aliases`] applies alias lists.
use pgarbor_catalog::model::{RelKind, RelShape};
use pgarbor_catalog::snapshot::UserTypeRef;
use pgarbor_catalog::{CatalogEnv, Relation};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::builtin_proc;
use pgarbor_types::context::CompositeField;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{
    DataType, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments, Ident, ObjectName,
    ObjectNamePart, Query, SetExpr, Statement, TableAlias, TableFactor, TableWithJoins,
};

use super::context::{Binder, ExprCtx};
use super::{coerce, cte, expr, expr_func, join, scope, select, types, values, virtual_wrap};
use crate::diag;
use crate::ir::{AccessNeeded, BoundExpr, ExprKind, FromItem, OutputColumn, QueryBody, RangeColumn, RangeEntry, RangeFunction, RangeKind, SampleMethod, TableSample, ColumnMark};
use crate::names::QualName;
use crate::parser;

/// Bind the whole FROM clause, returning the top-level (implicitly cross-joined) items.
///
/// The namespace index where this FROM list starts is kept in `QueryScope::from_depth`; items at
/// or after it were added by this list, and only LATERAL items (and implicitly lateral function
/// calls) may reference them. The previous value is restored on exit.
pub fn bind_from_clause(b: &mut Binder, from: &[TableWithJoins]) -> Result<Vec<FromItem>> {
    if from.is_empty() {
        return Ok(Vec::new());
    }
    let base = b.scope()?.namespace.len() as u32;
    let prev = b.scope()?.from_depth;
    b.scope_mut()?.from_depth = base;
    let result = bind_from_items(b, from);
    if let Ok(sc) = b.scope_mut() {
        sc.from_depth = prev;
    }
    result
}

/// Items of a FROM list: each comma item is a factor followed by its joins, in order.
fn bind_from_items(b: &mut Binder, from: &[TableWithJoins]) -> Result<Vec<FromItem>> {
    let mut out = Vec::with_capacity(from.len());
    for twj in from {
        out.push(bind_joined(b, twj, true)?);
    }
    Ok(out)
}

/// Stack PG's `transformFromClauseItem` uses for a join, in bytes.
const JOIN_FRAME: u32 = 336;

/// A factor followed by its joins. PG binds the outermost join first and its left side below it, so the factor is as deep
/// as there are joins; 54001 when that is too deep for it.
fn bind_joined(b: &mut Binder, twj: &TableWithJoins, lateral_ok: bool) -> Result<FromItem> {
    let frames = u32::try_from(twj.joins.len()).unwrap_or(u32::MAX).saturating_mul(JOIN_FRAME);
    b.enter(frames)?;
    let nullable = virtual_wrap::nullable_factors(twj);
    let outer = b.scope()?.virtual_wrap.nullable;
    let mut factors = nullable.iter().map(|n| *n || outer);
    b.scope_mut()?.virtual_wrap.nullable = factors.next().unwrap_or(outer);
    let mut item = bind_table_factor(b, &twj.relation, lateral_ok)?;
    for j in &twj.joins {
        b.scope_mut()?.virtual_wrap.nullable = factors.next().unwrap_or(outer);
        item = join::bind_join(b, item, j)?;
        b.scope_mut()?.virtual_wrap.nullable = outer;
        b.leave(JOIN_FRAME);
    }
    Ok(item)
}

/// Bind one table factor (without joins); registers range entry + namespace item in the innermost
/// scope and returns `FromItem::Range(rt_index)` (or the inner join tree for `NestedJoin`).
pub fn bind_table_factor(b: &mut Binder, tf: &TableFactor, lateral_ok: bool) -> Result<FromItem> {
    match tf {
        TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_hints,
            ..
        } => {
            let pos = b.pos(name);
            if sample.is_some() {
                return Err(diag::syntax_error_near("TABLESAMPLE", pos));
            }
            let clause = tablesample_hints(with_hints);
            if !with_hints.is_empty() && clause.is_none() {
                return Err(diag::syntax_error_near("WITH", pos));
            }
            if version.is_some() {
                return Err(diag::syntax_error_near("FOR", pos));
            }
            if !partitions.is_empty() {
                return Err(diag::syntax_error_near("PARTITION", pos));
            }
            if !index_hints.is_empty() {
                return Err(diag::syntax_error_near("USE", pos));
            }
            if json_path.is_some() {
                return Err(diag::unsupported_construct("JSON path in FROM", pos));
            }
            match args {
                Some(fa) => {
                    if fa.settings.is_some() {
                        return Err(diag::unsupported_construct("SETTINGS in a table function", pos));
                    }
                    bind_table_function(b, name, &fa.args, *with_ordinality, alias.as_ref())
                }
                None => {
                    // Reserved SQL value functions are function calls even without parentheses.
                    if is_sql_value_function(name) {
                        // The bare keyword is an expression written as an item (`parser_from_expr`).
                        let [ObjectNamePart::Identifier(keyword)] = name.0.as_slice() else {
                            return Err(PgError::internal("binder: value function without a name"));
                        };
                        let marker = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(crate::parser_from_expr::FROM_EXPR_MARKER))]);
                        let value = FunctionArg::Unnamed(FunctionArgExpr::Expr(value_function_expr(name, keyword)));
                        return bind_function_factor(b, &marker, vec![value], *with_ordinality, alias.as_ref());
                    }
                    if *with_ordinality {
                        return Err(diag::syntax_error_near("WITH", pos));
                    }
                    let item = bind_named_table(b, name, alias.as_ref())?;
                    if let Some(clause) = clause {
                        bind_tablesample(b, &item, pos, clause)?;
                    }
                    Ok(item)
                }
            }
        }
        TableFactor::Function { name, args, with_ordinality, alias, .. } => {
            // `LATERAL f(..)` parses to this form; it takes `ROWS FROM` and multi-array UNNEST too.
            bind_table_function(b, name, args, *with_ordinality, alias.as_ref())
        }
        TableFactor::UNNEST { alias, array_exprs, with_offset, with_offset_alias, with_ordinality } => {
            if *with_offset || with_offset_alias.is_some() {
                return Err(diag::unsupported_construct("UNNEST ... WITH OFFSET", None));
            }
            let args: Vec<FunctionArg> = array_exprs
                .iter()
                .map(|e| FunctionArg::Unnamed(FunctionArgExpr::Expr(e.clone())))
                .collect();
            let name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new("unnest"))]);
            bind_function_factor(b, &name, args, *with_ordinality, alias.as_ref())
        }
        TableFactor::Derived { lateral, subquery, alias, sample } => {
            if sample.is_some() {
                return Err(diag::syntax_error_near("TABLESAMPLE", None));
            }
            let lateral_here = *lateral && lateral_ok;
            if lateral_here {
                let outer = std::mem::replace(&mut b.scope_mut()?.in_from_subquery, true);
                let prev_lateral = push_lateral_active_scope(b)?;
                let result = bind_derived(b, subquery, true, alias.as_ref());
                restore_lateral_active_scope(b, prev_lateral);
                b.scope_mut()?.in_from_subquery = outer;
                return result;
            }
            let (base, saved) = hide_earlier_items(b)?;
            let hint_base = b.lateral_hint_items.len();
            if !*lateral {
                let level = b.scopes.len() - 1;
                b.lateral_hint_items.extend(saved.iter().enumerate().filter_map(|(offset, &(only, ok))| {
                    (!only || ok).then_some((level, base + offset))
                }));
            }
            let outer = std::mem::replace(&mut b.scope_mut()?.in_from_subquery, true);
            let result = bind_derived(b, subquery, false, alias.as_ref());
            b.scope_mut()?.in_from_subquery = outer;
            b.lateral_hint_items.truncate(hint_base);
            for (item, (only, ok)) in b.scope_mut()?.namespace.iter_mut().skip(base).zip(saved) {
                item.lateral_only = only;
                item.lateral_ok = ok;
            }
            result
        }
        TableFactor::NestedJoin { table_with_joins, alias } => {
            // PG's grammar: parentheses hold a joined table, and an aliased one is no longer that.
            if table_with_joins.joins.is_empty()
                && matches!(table_with_joins.relation, TableFactor::NestedJoin { alias: Some(_), .. })
            {
                return Err(diag::syntax_error_near(")", None));
            }
            let base = b.scope()?.namespace.len();
            let outer = b.scope()?.alias_floor;
            // PG `parse_clause.c`: conflicts with items outside the parenthesized join are checked
            // after the join subtree finishes binding, so a LATERAL reference inside sees ambiguity
            // (42P09) instead of failing eagerly with duplicate alias (42712).
            b.scope_mut()?.alias_floor = base;
            let item = bind_joined(b, table_with_joins, lateral_ok);
            b.scope_mut()?.alias_floor = outer;
            let mut item = item?;
            if let Some(alias) = alias {
                let named = join::apply_join_alias(b, base, alias, &item)?;
                if let FromItem::Join(j) = &mut item {
                    j.alias = Some(named);
                }
            } else {
                check_namespace_conflicts(b.scope()?, outer, base)?;
            }
            Ok(item)
        }
        other => {
            let pos = b.pos(other);
            let what = match other {
                TableFactor::JsonTable { .. } => "JSON_TABLE",
                TableFactor::OpenJsonTable { .. } => "OPENJSON",
                TableFactor::Pivot { .. } => "PIVOT",
                TableFactor::Unpivot { .. } => "UNPIVOT",
                TableFactor::MatchRecognize { .. } => "MATCH_RECOGNIZE",
                TableFactor::TableFunction { .. } => "TABLE() function in FROM",
                _ => "this FROM clause item",
            };
            Err(diag::unsupported_construct(what, pos))
        }
    }
}

/// `RangeEntry` for a catalog relation (not a view): columns = all `Relation::columns` (dropped
/// flagged), `alias` = alias or relation name, empty `AccessNeeded` with `select = true`.
pub fn relation_range_entry(b: &Binder, rel: &Relation, alias: Option<&str>, only: bool) -> Result<RangeEntry> {
    let schema = b
        .env
        .snapshot()
        .namespace(rel.namespace)
        .map(|n| n.name.clone())
        .ok_or_else(|| PgError::internal(format!("namespace of relation \"{}\" not found", rel.name)))?;
    let shape = b.env.stored_shape(rel.oid);
    let columns = rel
        .columns
        .iter()
        .map(|c| stored_column(shape.as_ref(), c.attnum, &c.name, c.type_id, c.dropped))
        .collect();
    Ok(RangeEntry {
        kind: RangeKind::Relation {
            oid: rel.oid,
            schema,
            name: rel.name.clone(),
            rel_kind: rel.kind,
            only,
            pseudo: None,
            sample: None,
        },
        alias: alias.map(str::to_string).unwrap_or_else(|| rel.name.clone()),
        columns,
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded { check_as: b.check_as, ..select_access() },
    })
}

/// The columns a function returning the composite type `rowtype` gives.
fn composite_columns(b: &Binder, rowtype: Oid, fields: &[CompositeField]) -> Vec<RangeColumn> {
    let shape = match b.env.snapshot().user_type(rowtype) {
        Some(UserTypeRef::RowType(relid)) => b.env.stored_shape(relid),
        _ => None,
    };
    // A table's recorded width follows its new columns, what a function gave does not.
    let shape = shape.map(|s| RelShape { natts: s.function_natts.unwrap_or(s.natts), ..s });
    (1i16..)
        .zip(fields)
        .map(|(attnum, f)| stored_column(shape.as_ref(), attnum, &f.name, f.type_id, f.dropped))
        .collect()
}

/// The range column of attribute `attnum`, as the stored text being bound sees it.
fn stored_column(shape: Option<&RelShape>, attnum: i16, name: &str, ty: TypeId, dropped: bool) -> RangeColumn {
    let lost = shape.and_then(|s| s.lost.iter().find(|l| l.attnum == attnum));
    match lost {
        Some(l) if dropped => RangeColumn { name: l.name.clone(), ty: TypeId::of(l.type_id), dropped: false, mark: ColumnMark::Gone },
        Some(l) if l.type_id != ty.oid => {
            RangeColumn { name: name.to_string(), ty: TypeId::of(l.type_id), dropped: false, mark: ColumnMark::Retyped(ty.oid) }
        }
        _ => RangeColumn { name: name.to_string(), ty, dropped, mark: column_mark(shape, attnum, dropped) },
    }
}

/// What column `attnum` of a relation with the recorded columns `shape` is to the stored text.
fn column_mark(shape: Option<&RelShape>, attnum: i16, dropped: bool) -> ColumnMark {
    match shape {
        Some(s) if attnum > s.natts => ColumnMark::Newer,
        Some(s) if dropped && !s.dropped.contains(&attnum) => ColumnMark::DroppedSince,
        _ => ColumnMark::Plain,
    }
}

/// Apply a `TableAlias` (name + column list) to `entry`: renames the first N visible columns;
/// too many aliases -> `diag::too_many_column_aliases`.
pub fn apply_column_aliases(b: &mut Binder, entry: &mut RangeEntry, alias: &TableAlias) -> Result<()> {
    if alias.columns.is_empty() {
        return Ok(());
    }
    // A column definition list (`AS t(a int)`) is only legal for record-returning functions, and
    // those are handled by `bind_function_factor`.
    if let Some(dt) = alias.columns.iter().find_map(|c| c.data_type.as_ref()) {
        return Err(diag::syntax_error_near(&dt.to_string(), None));
    }
    let takes_alias = |c: &RangeColumn| match c.mark {
        ColumnMark::DroppedSince => true,
        ColumnMark::Newer | ColumnMark::Gone => false,
        _ => !c.dropped,
    };
    let available = entry.columns.iter().filter(|c| takes_alias(c)).count();
    if alias.columns.len() > available {
        return Err(diag::too_many_column_aliases(&entry.alias, available, alias.columns.len(), None));
    }
    let names: Vec<String> = alias.columns.iter().map(|c| b.ident(&c.name)).collect();
    let mut names = names.into_iter();
    for col in entry.columns.iter_mut().filter(|c| takes_alias(c)) {
        match names.next() {
            Some(n) if col.dropped => drop(n),
            Some(n) => {
                col.name = n;
                if col.mark == ColumnMark::Plain {
                    col.mark = ColumnMark::Aliased;
                }
            }
            None => break,
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ helpers

/// Attach a position to an error (`None` clears it).
fn at(mut e: PgError, pos: Option<u32>) -> PgError {
    e.position = pos;
    e
}

/// Clear the position of an error raised while binding stored (non-user) text.
fn stored_text_error(mut e: PgError) -> PgError {
    e.position = None;
    e
}

fn select_access() -> AccessNeeded {
    AccessNeeded { select: true, ..AccessNeeded::default() }
}

/// Output columns of a bound query or VALUES list as range columns (none dropped).
fn range_columns(out: &[OutputColumn]) -> Vec<RangeColumn> {
    out.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() }).collect()
}

/// A query with no WITH / ORDER BY / LIMIT / FETCH / locking clause (plain `VALUES` body).
fn is_plain_query(q: &Query) -> bool {
    q.with.is_none() && q.order_by.is_none() && q.limit_clause.is_none() && q.fetch.is_none() && q.locks.is_empty()
}

/// `db.s.t` naming another database: 0A000 (only the connected database may be named).
fn check_database(b: &Binder, qn: &QualName) -> Result<()> {
    if let Some(cat) = qn.catalog.as_deref()
        && cat != b.ctx.session.database.as_str() {
            return Err(diag::cross_database_relation(&format!("{}.{}", cat, qn.display()), qn.pos));
        }
    Ok(())
}

/// Scratch key tracking enclosing scope indices currently binding a `LATERAL` derived table.
pub(super) const LATERAL_ACTIVE_SCOPES: &str = "lateral_active_scopes";

fn push_lateral_active_scope(b: &mut Binder) -> Result<Option<String>> {
    let level = b.scopes.len().checked_sub(1).ok_or_else(|| PgError::internal("binder: no open query scope"))?;
    let prev = b.scratch.get(LATERAL_ACTIVE_SCOPES).cloned();
    let next = match &prev {
        Some(existing) if !existing.is_empty() => format!("{existing},{level}"),
        _ => level.to_string(),
    };
    b.scratch.insert(LATERAL_ACTIVE_SCOPES, next);
    Ok(prev)
}

fn restore_lateral_active_scope(b: &mut Binder, prev: Option<String>) {
    match prev {
        Some(value) => {
            b.scratch.insert(LATERAL_ACTIVE_SCOPES, value);
        }
        None => {
            b.scratch.remove(LATERAL_ACTIVE_SCOPES);
        }
    }
}

/// PG `checkNameSpaceConflicts(pstate, namespace[outer..base], namespace[base..])` for an unaliased
/// parenthesized join once its subtree has finished binding.
fn check_namespace_conflicts(scope: &scope::QueryScope, outer: usize, base: usize) -> Result<()> {
    let plain_rel = |item: &scope::NsItem| -> Option<Oid> {
        let idx = (item.rt_index? as usize).checked_sub(1)?;
        let entry = scope.range_table.get(idx)?;
        if entry.written_alias || matches!(entry.kind, RangeKind::Relation { pseudo: Some(_), .. }) {
            return None;
        }
        match item.view {
            Some(view) => Some(view.oid),
            None => entry.relation_oid(),
        }
    };
    let lhs = scope.namespace.get(outer..base).unwrap_or(&[]);
    let rhs = scope.namespace.get(base..).unwrap_or(&[]);
    for ns1 in lhs {
        if !ns1.rel_visible {
            continue;
        }
        let Some(alias1) = ns1.alias.as_deref() else { continue };
        let rel1 = plain_rel(ns1);
        for ns2 in rhs {
            if !ns2.rel_visible || ns2.alias.as_deref() != Some(alias1) {
                continue;
            }
            let rel2 = plain_rel(ns2);
            if rel1.is_some() && rel2.is_some() && rel1 != rel2 {
                continue;
            }
            return Err(diag::duplicate_alias(alias1, None));
        }
    }
    Ok(())
}

/// Hide preceding FROM items for a non-LATERAL subquery. Save their flags so an enclosing
/// join's restrictions survive binding the subquery.
fn hide_earlier_items(b: &mut Binder) -> Result<(usize, Vec<(bool, bool)>)> {
    let scope = b.scope_mut()?;
    let base = scope.from_depth as usize;
    let mut saved = Vec::new();
    for item in scope.namespace.iter_mut().skip(base) {
        saved.push((item.lateral_only, item.lateral_ok));
        item.lateral_only = true;
        item.lateral_ok = false;
    }
    Ok((base, saved))
}

/// Push `entry` on the range table, add its namespace item (visible to later LATERAL items) and
/// return the FROM tree leaf.
fn register_entry(b: &mut Binder, entry: RangeEntry) -> Result<FromItem> {
    let rt = scope::add_range_entry(b, entry)?;
    scope::add_namespace_for_range(b, rt, true, true)?;
    let sc = b.scope_mut()?;
    if let Some(ns) = sc.namespace.last_mut() {
        ns.lateral_ok = true;
        ns.lateral_only = false;
    }
    Ok(FromItem::Range(rt))
}

/// A named FROM item: a CTE of the visible WITH clauses, else a catalog relation (views expand).
fn bind_named_table(b: &mut Binder, name: &ObjectName, alias: Option<&TableAlias>) -> Result<FromItem> {
    let qn = b.qual(name)?;
    let pos = qn.pos;
    check_database(b, &qn)?;
    let alias_name: Option<String> = alias.map(|a| b.ident(&a.name));

    if qn.schema.is_none() && qn.catalog.is_none()
        && let Some(cr) = cte::find_cte(b, &qn.name, pos)? {
            let kind = RangeKind::Cte { cte_index: cr.cte_index, levels_up: cr.levels_up, recursive_self: cr.recursive_self, collations: cr.collations, frame: cr.frame };
            let mut entry = RangeEntry {
                kind,
                alias: alias_name.clone().unwrap_or_else(|| qn.name.clone()),
                columns: range_columns(&cr.columns),
                lateral: false,
                visible: true,
                written_alias: false,
                access: AccessNeeded::default(),
            };
            if let Some(a) = alias {
                super::cte_search::check_self_aliases(b, cr.frame, cr.cte_index, cr.recursive_self, &entry.alias, a)?;
                apply_column_aliases(b, &mut entry, a)?;
            }
            let item = register_entry(b, entry)?;
            if let FromItem::Range(rt) = &item {
                if cr.recursive_self {
                    super::cte_search::apply_hidden_star(b, cr.frame, cr.cte_index, *rt);
                } else {
                    // PG markTargetListOrigin RTE_CTE: everything but a self reference.
                    b.scope_mut()?.cte_origins.push((*rt, cr.columns.iter().map(|c| c.origin).collect()));
                }
            }
            return Ok(item);
        }

    if qn.schema.is_none() && qn.catalog.is_none() && !b.storing_definition
        && let Some(table) = super::plhook::transition_table(b.src, &qn.name) {
            let rel = b
                .env
                .snapshot()
                .relation(table.relation)
                .ok_or_else(|| PgError::internal(format!("table of transition table \"{}\" not found", qn.name)))?;
            let mut entry = relation_range_entry(b, rel, Some(alias_name.as_deref().unwrap_or(&qn.name)), false)?;
            entry.kind = RangeKind::Transition { name: qn.name.clone(), table };
            entry.access = AccessNeeded::default();
            if let Some(a) = alias {
                apply_column_aliases(b, &mut entry, a)?;
            }
            return register_entry(b, entry);
        }

    let env: &CatalogEnv = b.env;
    // `SELECT * FROM seq`: a sequence reads as a one-row relation (last_value, log_cnt, is_called).
    if let Ok(Some(pgarbor_catalog::snapshot::ClassRef::Sequence(seq_oid))) = env.lookup_class(qn.schema.as_deref(), &qn.name)
        && let Some(seq) = env.snapshot().sequence(seq_oid) {
            let schema = env
                .snapshot()
                .namespace(seq.namespace)
                .map(|n| n.name.clone())
                .ok_or_else(|| PgError::internal(format!("namespace of sequence \"{}\" not found", seq.name)))?;
            let columns = vec![
                RangeColumn { name: "last_value".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() },
                RangeColumn { name: "log_cnt".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() },
                RangeColumn { name: "is_called".to_string(), ty: TypeId::of(oids::BOOL), dropped: false, mark: Default::default() },
            ];
            let mut entry = RangeEntry {
                kind: RangeKind::Relation {
                    oid: seq_oid,
                    schema,
                    name: seq.name.clone(),
                    rel_kind: RelKind::Sequence,
                    only: false,
                    pseudo: None,
                    sample: None,
                },
                alias: alias_name.clone().unwrap_or_else(|| seq.name.clone()),
                columns,
                lateral: false,
                visible: true,
                written_alias: alias.is_some(),
                access: AccessNeeded { check_as: b.check_as, ..select_access() },
            };
            if let Some(a) = alias {
                apply_column_aliases(b, &mut entry, a)?;
            }
            return register_entry(b, entry);
        }
    // Naming a schema needs USAGE on it (PG `LookupExplicitNamespace`); a stored view or rule
    // was checked when it was defined.
    if let Some(schema) = qn.schema.as_deref()
        && b.expanding_views.is_empty() && b.check_as.is_none() {
            match env.namespace_for_use(schema) {
                Err(e) if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE => return Err(at(e, pos)),
                _ => {}
            }
        }
    let rel = match env.resolve_relation(qn.schema.as_deref(), &qn.name) {
        Ok(rel) => rel,
        Err(e) if qn.schema.is_none() && qn.catalog.is_none() && cte::is_future_cte(b, &qn.name) => {
            // PG `errorMissingRTE`: a WITH item that cannot be referenced from here (forward or self reference).
            let e = e
                .with_detail(format!(
                    "There is a WITH item named \"{}\", but it cannot be referenced from this part of the query.",
                    qn.name
                ))
                .with_hint("Use WITH RECURSIVE, or re-order the WITH items to remove forward references.");
            return Err(at(e, pos));
        }
        Err(e) => return Err(at(e, pos)),
    };
    // Virtual system views (oid < FIRST_NORMAL_OID) are served by their vrel producer; their stored
    // definition is for pg_get_viewdef only (vrel/mod.rs). Expand `information_schema.column_udt_usage`
    // (oid 13376) from its stored PG 18.7 SQL view definition so planner PHVs preserve references to its
    // underlying base relations (e.g. `c.relname`).
    // Text that is only stored (a view's query, `keep_virtual_columns`) names the views it reads: they are expanded when
    // it is read, so making a view costs the same whatever is below it.
    const IS_COLUMN_UDT_USAGE: Oid = 13376;
    let stored_only = b.storing_definition || b.keep_virtual_columns;
    if rel.kind == RelKind::View && (!rel.is_virtual() || rel.oid == IS_COLUMN_UDT_USAGE) && !stored_only {
        return expand_view(b, rel, alias_name, alias, pos);
    }
    if rel.kind == RelKind::CompositeType {
        let e = PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", qn.name))
            .with_detail("This operation is not supported for composite types.");
        return Err(at(e, pos));
    }
    let only = crate::names::is_only_marked(name);
    if !only {
        b.inherited.push(rel.oid);
    }
    let mut entry = relation_range_entry(b, rel, alias_name.as_deref(), only)?;
    entry.written_alias = alias.is_some() && !alias_name.as_deref().is_some_and(|a| b.env.stored_alias_is_generated(a));
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    // Row-level security: the table reads through its SELECT policies (binder::rls).
    // Stored text takes no policy: they apply when it is read.
    let entry = if stored_only { entry } else { super::rls::wrap_select(b, rel, entry)? };
    register_entry(b, entry)
}

/// Expand a view: re-parse its stored definition and bind it as a sub-select whose output names
/// are the view's column names (PG `ApplyRetrieveRule`, here at bind time).
fn expand_view(
    b: &mut Binder,
    rel: &Relation,
    alias_name: Option<String>,
    alias: Option<&TableAlias>,
    pos: Option<u32>,
) -> Result<FromItem> {
    let bound = bind_view_query(b, rel, pos)?;
    let mut columns = range_columns(&bound.output);
    if let Some(shape) = b.env.stored_shape(rel.oid) {
        for (attnum, column) in (1i16..).zip(columns.iter_mut()) {
            column.mark = column_mark(Some(&shape), attnum, false);
        }
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(bound) },
        alias: alias_name.unwrap_or_else(|| rel.name.clone()),
        columns,
        lateral: false,
        visible: true,
        written_alias: alias.is_some(),
        access: AccessNeeded { check_as: b.check_as, view: Some(rel.oid), ..select_access() },
    };
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    register_entry(b, entry)
}

/// Bind the stored definition of view `rel`; its output has the names of the view's columns.
pub(super) fn bind_view_query(b: &mut Binder, rel: &Relation, pos: Option<u32>) -> Result<crate::ir::BoundQuery> {
    let view = rel
        .view
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("view \"{}\" has no definition", rel.name)))?;
    if b.expanding_views.contains(&rel.oid) {
        let e = PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("infinite recursion detected in rules for relation \"{}\"", rel.name),
        );
        return Err(at(e, pos));
    }
    // Inside another stored query (matview refresh), this view's names are its own dependencies.
    let _stored = b.env.enter_stored(&view.query.sql, &view.query.depends_on);
    let _casts = b.env.enter_stored_casts(&view.query);
    let raw = parser::parse_one(&view.query.sql).map_err(stored_text_error)?;
    let query: &Query = match raw.as_ast() {
        Some(Statement::Query(q)) => q,
        _ => {
            return Err(PgError::internal(format!(
                "stored definition of view \"{}\" is not a query",
                rel.name
            )))
        }
    };
    let names: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| c.name.clone()).collect();

    // A direct reference from the statement being bound (not one made while expanding another
    // view) is a Normal dependency on the view itself, as PG's rewriter records it. The base
    // relations the view expands to are reached transitively through that view.
    if b.expanding_views.is_empty() {
        let dep = pgarbor_catalog::ObjectAddress::new(pgarbor_catalog::ObjClass::Relation, rel.oid);
        if !b.deps.contains(&dep) {
            b.deps.push(dep);
        }
    }
    // Only a statement that would run the view is refused, not one that stores a reference to it.
    if !b.storing_definition {
        b.env.check_view_access(rel.oid, &rel.name)?;
    }
    if !b.views.contains(&rel.oid) {
        b.views.push(rel.oid);
    }
    b.expanding_views.push(rel.oid);
    // PG `setRuleCheckAsUser`: the view's relations are checked as its owner, unless it is
    // `security_invoker`, which checks them as the current user even below another view.
    let check_as = (!super::ddl_view::is_security_invoker(rel)).then_some(rel.owner);
    let depth = std::mem::take(&mut b.depth);
    let stored = std::sync::Arc::new(crate::source::SourceMap::new(&view.query.sql));
    let outer_src = b.stored_src.replace(stored);
    let bound = b
        .with_check_as(check_as, |b| b.in_stored_text(|b| select::bind_subselect(b, query, &names)))
        .map_err(stored_text_error);
    b.depth = depth;
    b.stored_src = outer_src;
    b.expanding_views.pop();
    let mut bound = bound?;
    // PG reports a view as the owner of its columns: `markTargetListOrigin` takes the view relation
    // at parse time and does not drill down into it, so the origin is the view itself, not the
    // base column its definition reads.
    for (i, col) in bound.output.iter_mut().enumerate() {
        col.origin = Some(crate::ir::ColumnOrigin { table: rel.oid, attnum: i16::try_from(i + 1).unwrap_or(i16::MAX) });
    }
    Ok(bound)
}

/// A derived table: `(SELECT ...)`, `(VALUES ...)` or `LATERAL (...)`.
fn bind_derived(b: &mut Binder, subquery: &Query, lateral: bool, alias: Option<&TableAlias>) -> Result<FromItem> {
    if is_plain_query(subquery)
        && let SetExpr::Values(values_body) = &*subquery.body {
            let bv = values::bind_values_body(b, values_body, None)?;
            let columns = range_columns(&values::values_output_columns(&bv, &[]));
            let alias_name = match alias {
                Some(a) => b.ident(&a.name),
                None => "*VALUES*".to_string(),
            };
            let mut entry = RangeEntry {
                kind: RangeKind::Values { values: bv },
                alias: alias_name,
                columns,
                lateral,
                visible: true,
                written_alias: false,
                access: AccessNeeded::default(),
            };
            if let Some(a) = alias {
                apply_column_aliases(b, &mut entry, a)?;
            }
            return register_derived(b, entry, alias.is_some());
        }
    let bq = select::bind_subselect(b, subquery, &[])?;
    let columns = range_columns(&bq.output);
    let one_column = alias.is_some_and(|a| a.name.quote_style == Some(crate::parser_sqljson::ONE_COLUMN_ALIAS));
    if one_column && columns.len() != 1 {
        return Err(diag::subquery_one_column(None));
    }
    let alias_name = match alias {
        Some(a) => b.ident(&a.name),
        None => "unnamed_subquery".to_string(),
    };
    let mut entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(bq) },
        alias: alias_name,
        columns,
        lateral,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias {
        super::cte_search::check_wrapper_columns(b, &entry.alias, entry.columns.len(), a.columns.len())?;
        apply_column_aliases(b, &mut entry, a)?;
    }
    register_derived(b, entry, alias.is_some())
}

/// Register a sub-select or VALUES item. Without an alias it has no name to refer to or to clash
/// with (PG `addRangeTableEntryForSubquery`).
fn register_derived(b: &mut Binder, entry: RangeEntry, named: bool) -> Result<FromItem> {
    if named {
        return register_entry(b, entry);
    }
    // Nor can a locking clause name it, whatever name it is printed under.
    let entry = RangeEntry { visible: false, ..entry };
    let rt = scope::add_range_entry(b, entry)?;
    scope::add_namespace_for_range(b, rt, false, true)?;
    if let Some(ns) = b.scope_mut()?.namespace.last_mut() {
        ns.lateral_ok = true;
        ns.lateral_only = false;
    }
    Ok(FromItem::Range(rt))
}

/// A table function in FROM (`f(args)`, `UNNEST(..)`, `t(args)` with a table-function argument
/// list). Function calls here are implicitly LATERAL. Column naming follows PG
/// `addRangeTableEntryForFunction` / `chooseScalarFunctionAlias`.
fn is_sql_value_function(name: &ObjectName) -> bool {
    let [ObjectNamePart::Identifier(id)] = name.0.as_slice() else {
        return false;
    };
    id.quote_style.is_none()
        && matches!(
            id.value.to_ascii_lowercase().as_str(),
            "current_catalog" | "current_date" | "current_role" | "current_schema" | "current_time"
                | "current_timestamp" | "current_user" | "localtime" | "localtimestamp" | "session_user" | "system_user"
                | "user"
        )
}

/// A value keyword as the expression parser reads it: most are calls without arguments.
fn value_function_expr(name: &ObjectName, keyword: &Ident) -> Expr {
    if ["current_role", "current_schema", "system_user"].iter().any(|k| keyword.value.eq_ignore_ascii_case(k)) {
        return Expr::Identifier(keyword.clone());
    }
    Expr::Function(Function {
        name: name.clone(),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::None,
        within_group: Vec::new(),
        filter: None,
        null_treatment: None,
        over: None,
    })
}

/// A function call in FROM: `ROWS FROM (..)`, multi-array `unnest`, or a single function.
fn bind_table_function(
    b: &mut Binder,
    name: &ObjectName,
    args: &[FunctionArg],
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    if is_marker_name(name, parser::ROWS_FROM_MARKER) {
        return bind_rows_from(b, args.to_vec(), with_ordinality, alias);
    }
    if let Some(members) = multi_array_unnest_members(name, args) {
        return bind_rows_from(b, members, with_ordinality, alias);
    }
    bind_function_factor(b, name, args.to_vec(), with_ordinality, alias)
}

fn bind_function_factor(
    b: &mut Binder,
    name: &ObjectName,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    // PG `parser_errposition` at the function name of the FROM item.
    let pos = b.pos(name);
    if is_marker_name(name, crate::parser_sqljson::SQLJSON_MARKER) {
        return bind_json_table(b, &args, with_ordinality, alias);
    }
    if is_marker_name(name, crate::parser_xml::XML_MARKER) && super::expr_xml::is_table(&args) {
        return bind_xml_table(b, name, args, with_ordinality, alias);
    }
    let table_alias: Option<String> = alias.map(|a| b.ident(&a.name));
    let wrapped = match args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] if is_marker_name(name, crate::parser_from_expr::FROM_EXPR_MARKER) => {
            Some(e.clone())
        }
        _ => None,
    };
    let (item_name, mut call) = match wrapped {
        // An expression written like a call (`CAST`, `SUBSTRING`, ..) is named as its output column would be.
        Some(e) => {
            let item_name = super::target::figure_colname(b, &e)?;
            (item_name, super::expr::bind_expr(b, &e, ExprCtx::function_in_from())?)
        }
        None => {
            let qn = b.qual(name)?;
            check_database(b, &qn)?;
            if args.len() > 1 && qn.name == "unnest" && qn.schema.is_none() {
                return bind_multi_unnest(b, args, with_ordinality, table_alias, alias);
            }
            let func = Function {
                name: name.clone(),
                uses_odbc_syntax: false,
                parameters: FunctionArguments::None,
                args: FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args, clauses: Vec::new() }),
                within_group: Vec::new(),
                filter: None,
                null_treatment: None,
                over: None,
            };
            let call = expr_func::bind_function_call(b, &func, ExprCtx::function_in_from())?;
            (qn.name, call)
        }
    };
    let branch_columns = branch_table_columns(b, &mut call)?;
    let func_oid = match &call.kind {
        ExprKind::FuncCall(fc) => Some(fc.func),
        _ => None,
    };
    let ret = call.ty;

    let any_typed = alias.is_some_and(|a| a.columns.iter().any(|c| c.data_type.is_some()));
    let all_typed = alias.is_some_and(|a| !a.columns.is_empty() && a.columns.iter().all(|c| c.data_type.is_some()));
    let outs = function_out_columns(b, func_oid, &call);
    let is_record = ret.oid == oids::RECORD;
    let rowtype = pgarbor_types::registry::base_type(b.env, ret.oid);
    let composite = !is_record && b.env.type_info(rowtype).is_some_and(|t| t.is_composite());
    // PG `get_expr_result_type`: a pseudo-type result (not void, cstring, record or composite) gives the
    // call no row description, so the function cannot be called in FROM (PG `get_type_func_class` treats
    // void and cstring as scalars). Pseudo-typed arrays such as `_record` are ordinary arrays.
    let pseudo_result = !is_record && !composite && outs.is_empty() && ret.oid != oids::VOID && ret.oid != oids::CSTRING
        && b.env.type_info(ret.oid).is_some_and(|t| t.typtype == b'p' && t.elem == 0);
    // Errors about a column definition list that must not be there point at its first column.
    let defs_pos = alias.and_then(|a| a.columns.first()).and_then(|c| b.pos_span(c.name.span));
    if pseudo_result {
        // PG checks the column definition list first: for any result that is not a record or a composite
        // type, a list is refused as only allowed for "record" (parse_relation.c, the coldeflist switch).
        if any_typed {
            return Err(only_record_error(defs_pos));
        }
        let fname = func_oid
            .and_then(|f| match b.env.snapshot().function(f) {
                Some(func) => Some(func.name.clone()),
                None => pgarbor_types::catalog_data::builtin_proc(f).map(|p| p.name.to_string()),
            })
            .unwrap_or_default();
        let mut e = PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("function \"{fname}\" in FROM has unsupported return type {}", pgarbor_types::names::display_name(b.env, ret.oid)),
        );
        e.position = pos;
        return Err(e);
    }

    let mut names_from_defs = false;
    let mut fn_columns: Vec<RangeColumn> = if let Some(columns) = branch_columns {
        if any_typed {
            return Err(PgError::unimplemented("feat-sql", "a column definition list for pgarbor_table_at"));
        }
        columns
    } else if !outs.is_empty() {
        if any_typed {
            return Err(unwanted_defs_error(is_record, composite, defs_pos));
        }
        outs.iter()
            .map(|(n, t)| RangeColumn { name: n.clone(), ty: TypeId::of(*t), dropped: false, mark: Default::default() })
            .collect()
    } else if is_record {
        let defs = match alias {
            Some(a) if all_typed => &a.columns,
            _ => return Err(required_record_error(pos)),
        };
        names_from_defs = true;
        let mut cols = Vec::with_capacity(defs.len());
        for d in defs {
            let dt = match &d.data_type {
                Some(dt) => dt,
                None => return Err(required_record_error(pos)),
            };
            let col_name = b.ident(&d.name);
            let ty = types::resolve_data_type(b, dt, types::custom_type_pos(b, dt))?.id;
            // PG `addRangeTableEntryForFunction` -> `CheckAttributeNamesTypes(CHKATYPE_ANYRECORD)`: a column
            // of a pseudo-type is refused (no position), except `record` and `record[]`, whose values
            // carry their own structure at run time.
            let anon_record = matches!(ty.oid, pgarbor_types::oids::RECORD | pgarbor_types::oids::RECORD_ARRAY);
            if !anon_record && pgarbor_types::registry::type_info(b.env, ty.oid)?.is_pseudo() {
                let shown = b.type_name(ty);
                return Err(pgarbor_catalog::errors::column_has_pseudo_type(&col_name, &shown));
            }
            cols.push(RangeColumn { name: col_name, ty, dropped: false, mark: Default::default() });
        }
        describe_json_record(b, &item_name, &mut call, &cols)?;
        cols
    } else if composite {
        if any_typed {
            return Err(unwanted_defs_error(is_record, composite, defs_pos));
        }
        let fields = b
            .env
            .composite_fields(rowtype)
            .ok_or_else(|| PgError::internal(format!("no attributes known for composite type {rowtype}")))?;
        composite_columns(b, rowtype, &fields)
    } else {
        if any_typed {
            return Err(unwanted_defs_error(is_record, composite, defs_pos));
        }
        // Single scalar result: named after the only OUT parameter, else the table alias, else the
        // function name (PG `chooseScalarFunctionAlias`).
        let col_name = single_out_name(b, func_oid)
            .or_else(|| table_alias.clone())
            .unwrap_or_else(|| item_name.clone());
        vec![RangeColumn { name: col_name, ty: ret, dropped: false, mark: Default::default() }]
    };

    let fn_count = fn_columns.len();
    if with_ordinality {
        fn_columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: table_alias.unwrap_or_else(|| item_name.clone()),
        columns: fn_columns,
        lateral: true,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias
        && !names_from_defs {
            apply_column_aliases(b, &mut entry, a)?;
        }
    let fn_part: Vec<RangeColumn> = entry.columns[..fn_count].to_vec();
    entry.kind = RangeKind::Function {
        funcs: vec![RangeFunction { expr: call, columns: fn_part }],
        with_ordinality,
    };
    register_entry(b, entry)
}

/// `FROM JSON_TABLE(..)`: a function item whose columns the table itself declares.
fn bind_json_table(b: &mut Binder, args: &[FunctionArg], with_ordinality: bool, alias: Option<&TableAlias>) -> Result<FromItem> {
    let (call, columns) = super::expr_sqljson::bind_table(b, args)?;
    register_table(b, "json_table", call, columns, with_ordinality, alias)
}

fn bind_xml_table(
    b: &mut Binder,
    name: &ObjectName,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    let func = Function {
        name: name.clone(),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList { duplicate_treatment: None, args, clauses: Vec::new() }),
        within_group: Vec::new(),
        filter: None,
        null_treatment: None,
        over: None,
    };
    let (call, columns) = super::expr_xml::bind_table(b, &func)?;
    register_table(b, "xmltable", call, columns, with_ordinality, alias)
}

/// The range entry of a table function written as syntax (`JSON_TABLE`, `XMLTABLE`).
fn register_table(
    b: &mut Binder,
    default_name: &str,
    call: BoundExpr,
    mut columns: Vec<RangeColumn>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    let count = columns.len();
    if with_ordinality {
        columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: alias.map_or_else(|| default_name.to_string(), |a| b.ident(&a.name)),
        columns,
        lateral: true,
        visible: true,
        written_alias: alias.is_some(),
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias {
        // PG names the table function, not the alias, when the list is too long (`parse_relation.c`).
        let available = entry.columns.iter().filter(|c| !c.dropped).count();
        if a.columns.len() > available {
            return Err(diag::table_function_column_aliases(&default_name.to_ascii_uppercase(), available, a.columns.len()));
        }
        apply_column_aliases(b, &mut entry, a)?;
    }
    let own = entry.columns[..count].to_vec();
    entry.kind = RangeKind::Function { funcs: vec![RangeFunction { expr: call, columns: own }], with_ordinality };
    register_entry(b, entry)
}

/// `unnest(a, b, ...)` in FROM (PG: the arrays expand side by side, as with `ROWS FROM`): one unnest call
/// per argument. The function scan zips them and pads the shorter ones with NULL.
fn bind_multi_unnest(
    b: &mut Binder,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    table_alias: Option<String>,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    let mut calls: Vec<BoundExpr> = Vec::with_capacity(args.len());
    for arg in args {
        let func = Function {
            name: builtin_unnest_name(),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![arg],
                clauses: Vec::new(),
            }),
            within_group: Vec::new(),
            filter: None,
            null_treatment: None,
            over: None,
        };
        calls.push(expr_func::bind_function_call(b, &func, ExprCtx::function_in_from())?);
    }
    let fn_count = calls.len();
    let mut columns: Vec<RangeColumn> = calls
        .iter()
        .map(|c| RangeColumn { name: "unnest".to_string(), ty: c.ty, dropped: false, mark: Default::default() })
        .collect();
    if with_ordinality {
        columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: table_alias.unwrap_or_else(|| "unnest".to_string()),
        columns,
        lateral: true,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    let funcs: Vec<RangeFunction> = calls
        .into_iter()
        .zip(entry.columns[..fn_count].iter())
        .map(|(expr, col)| RangeFunction { expr, columns: vec![col.clone()] })
        .collect();
    entry.kind = RangeKind::Function { funcs, with_ordinality };
    register_entry(b, entry)
}

/// A `TABLESAMPLE` clause as carried by the parser's marker table hints.
struct SampleClause<'a> {
    method: &'a Function,
    repeatable: Option<&'a Function>,
}

fn tablesample_hints(hints: &[Expr]) -> Option<SampleClause<'_>> {
    let marked = |e: &Expr, marker: &str| matches!(e, Expr::Function(f) if f.name.0.first().and_then(|p| p.as_ident()).is_some_and(|i| i.value == marker));
    match hints {
        [m @ Expr::Function(method), rest @ ..] if marked(m, parser::TABLESAMPLE_MARKER) => {
            let repeatable = match rest {
                [] => None,
                [r @ Expr::Function(f)] if marked(r, parser::REPEATABLE_MARKER) => Some(f),
                _ => return None,
            };
            Some(SampleClause { method, repeatable })
        }
        _ => None,
    }
}

/// The plain expression list of a marker call (PG `expr_list`).
fn sample_args(f: &Function) -> Result<Vec<&Expr>> {
    let bad = || diag::syntax_error_near("(", None);
    match &f.args {
        FunctionArguments::List(l) if l.duplicate_treatment.is_none() && l.clauses.is_empty() => l
            .args
            .iter()
            .map(|a| match a {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(e),
                _ => Err(bad()),
            })
            .collect(),
        _ => Err(bad()),
    }
}

/// The table of a range entry, which row security may have put into a sub-select. The planner takes it out again
/// (`secured_table`), so what is stored there belongs to the level of `entry` itself.
fn sampled_table(entry: &mut RangeEntry) -> Option<&mut RangeKind> {
    if !entry.access.rls_wrapper {
        return Some(&mut entry.kind);
    }
    let RangeKind::Subquery { query } = &mut entry.kind else { return None };
    let QueryBody::Select(sel) = &mut query.body else { return None };
    sel.range_table.first_mut().map(|table| &mut table.kind)
}

/// PG `transformRangeTableSample`: check the relation kind, the method and the argument count, then
/// bind the arguments, which see no other item of this FROM level.
fn bind_tablesample(b: &mut Binder, item: &FromItem, rel_pos: Option<u32>, clause: SampleClause<'_>) -> Result<()> {
    let wrong_object = || {
        at(
            PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "TABLESAMPLE clause can only be applied to tables and materialized views",
            ),
            rel_pos,
        )
    };
    let FromItem::Range(rt) = item else { return Err(wrong_object()) };
    let index = (*rt as usize).checked_sub(1).ok_or_else(|| PgError::internal("invalid range table index"))?;
    match b.scope_mut()?.range_table.get_mut(index).and_then(sampled_table) {
        Some(RangeKind::Relation {
            rel_kind: RelKind::Table | RelKind::MatView | RelKind::PartitionedTable, ..
        }) => {}
        _ => return Err(wrong_object()),
    }

    let names = &clause.method.name.0[1..];
    let method_pos = names.first().and_then(|p| p.as_ident()).and_then(|i| b.pos(&ObjectName(vec![ObjectNamePart::Identifier(i.clone())])));
    let parts: Vec<String> = names.iter().filter_map(|p| p.as_ident()).map(|i| b.ident(i)).collect();
    let (method, arg_type) = match parts.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["bernoulli"] | ["pg_catalog", "bernoulli"] => (SampleMethod::Bernoulli, TypeId::of(oids::FLOAT4)),
        ["system"] | ["pg_catalog", "system"] => (SampleMethod::System, TypeId::of(oids::FLOAT4)),
        other => {
            // Check installed `tsm_system_rows` / `tsm_system_time` extension handlers.
            let (target_schema, target_name) = match other {
                [name] => (None, *name),
                [schema, name] => (Some(*schema), *name),
                _ => {
                    return Err(at(
                        PgError::new(SqlState::UNDEFINED_OBJECT, format!("tablesample method {} does not exist", parts.join("."))),
                        method_pos,
                    ));
                }
            };
            let snap = b.env.snapshot();
            let handler_sym = b.env.path().effective_for_relations.iter().find_map(|ns_oid| {
                let ns_match = match target_schema {
                    Some(s) => snap.namespace(*ns_oid).is_some_and(|n| n.name == s),
                    None => true,
                };
                if !ns_match {
                    return None;
                }
                snap.functions_in_namespace(*ns_oid, target_name).into_iter().find_map(|f| {
                    if matches!(f.body.as_str(), "tsm_system_rows_handler" | "tsm_system_time_handler") {
                        Some(f.body.as_str())
                    } else {
                        None
                    }
                })
            });
            let Some(sym) = handler_sym else {
                return Err(at(
                    PgError::new(SqlState::UNDEFINED_OBJECT, format!("tablesample method {} does not exist", parts.join("."))),
                    method_pos,
                ));
            };
            if clause.repeatable.is_some() {
                return Err(at(
                    PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("tablesample method {} does not support REPEATABLE", parts.join(".")),
                    ),
                    method_pos,
                ));
            }
            if sym == "tsm_system_rows_handler" {
                (SampleMethod::SystemRows, TypeId::of(oids::INT8))
            } else {
                (SampleMethod::SystemTime, TypeId::of(oids::FLOAT8))
            }
        }
    };
    let args = sample_args(clause.method)?;
    let [percent] = args.as_slice() else {
        return Err(at(
            PgError::new(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                format!("tablesample method {} requires 1 argument, not {}", method.name(), args.len()),
            ),
            method_pos,
        ));
    };
    let seed = match clause.repeatable.map(sample_args).transpose()?.as_deref() {
        None => None,
        Some([e]) => Some(*e),
        Some(_) => return Err(diag::syntax_error_near(",", None)),
    };

    let (base, saved) = hide_earlier_items(b)?;
    // A LATERAL subquery could see the items before this relation, so errors suggest it.
    let hint_base = b.lateral_hint_items.len();
    let level = b.scopes.len() - 1;
    let earlier = saved.len().saturating_sub(1);
    b.lateral_hint_items.extend(
        saved.iter().take(earlier).enumerate().filter_map(|(offset, &(only, ok))| (!only || ok).then_some((level, base + offset))),
    );
    let bound = (|| {
        let arg = expr::bind_arg(b, percent, ExprCtx::function_in_from())?;
        let percent = coerce::coerce_to_specific(b, &arg, arg_type, "TABLESAMPLE")?;
        let repeatable = match seed {
            Some(e) => {
                let arg = expr::bind_arg(b, e, ExprCtx::function_in_from())?;
                Some(coerce::coerce_to_specific(b, &arg, TypeId::of(oids::FLOAT8), "REPEATABLE")?)
            }
            None => None,
        };
        Ok::<_, PgError>(TableSample { method, percent, repeatable })
    })();
    b.lateral_hint_items.truncate(hint_base);
    for (item, (only, ok)) in b.scope_mut()?.namespace.iter_mut().skip(base).zip(saved) {
        item.lateral_only = only;
        item.lateral_ok = ok;
    }
    let bound = bound?;
    if let Some(RangeKind::Relation { sample, .. }) = b.scope_mut()?.range_table.get_mut(index).and_then(sampled_table) {
        *sample = Some(Box::new(bound));
    }
    Ok(())
}

/// Is `name` the single-identifier marker `marker` (`crate::parser::ROWS_FROM_MARKER` and friends)?
fn is_marker_name(name: &ObjectName, marker: &str) -> bool {
    name.0.len() == 1 && name.0[0].as_ident().is_some_and(|i| i.value == marker)
}

/// `unnest(a, b, ..)` with several arguments in FROM is `ROWS FROM (unnest(a), unnest(b), ..)`: the
/// one-array `unnest` candidates do not take several arrays, so the call is split into one member per array.
/// None for any other call (including a single argument, which binds as an ordinary call).
fn multi_array_unnest_members(name: &ObjectName, args: &[FunctionArg]) -> Option<Vec<FunctionArg>> {
    let parts = &name.0;
    let last = parts.last()?.as_ident()?;
    let matches = |id: &Ident, name: &str| {
        if id.quote_style.is_some() { id.value == name } else { id.value.eq_ignore_ascii_case(name) }
    };
    if args.len() < 2 || !matches(last, "unnest") || parts.len() != 1 {
        return None;
    }
    let mut members = Vec::with_capacity(args.len());
    for arg in args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg else { return None };
        let func = Function {
            name: builtin_unnest_name(),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(e.clone()))],
                clauses: Vec::new(),
            }),
            within_group: Vec::new(),
            filter: None,
            null_treatment: None,
            over: None,
        };
        members.push(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Function(func))));
    }
    Some(members)
}

fn builtin_unnest_name() -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(Ident::new("pg_catalog")), ObjectNamePart::Identifier(Ident::new("unnest"))])
}

/// One member of `ROWS FROM (..)`: the call and its optional column definition list (the parser wraps a
/// member with `AS (..)` in `crate::parser::ROWS_FROM_COLDEF_MARKER`).
fn rows_from_member(arg: FunctionArg) -> Result<(Function, Vec<(Ident, DataType)>)> {
    let bad = || diag::syntax_error_near("(", None);
    let expr = match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => e,
        _ => return Err(bad()),
    };
    let f = match expr {
        Expr::Function(f) => f,
        _ => return Err(bad()),
    };
    if !is_marker_name(&f.name, parser::ROWS_FROM_COLDEF_MARKER) {
        return Ok((f, Vec::new()));
    }
    let list = match f.args {
        FunctionArguments::List(l) => l,
        _ => return Err(bad()),
    };
    let mut it = list.args.into_iter();
    let inner = match it.next() {
        Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Function(inner)))) => inner,
        _ => return Err(bad()),
    };
    let mut defs = Vec::new();
    for a in it {
        match a {
            FunctionArg::Named { name, arg: FunctionArgExpr::Expr(Expr::Cast { data_type, .. }), .. }
            | FunctionArg::ExprNamed {
                name: Expr::Identifier(name), arg: FunctionArgExpr::Expr(Expr::Cast { data_type, .. }), ..
            } => {
                defs.push((name, data_type));
            }
            _ => return Err(bad()),
        }
    }
    Ok((inner, defs))
}

/// `ROWS FROM (f(..), g(..) AS (a int, ..)) [WITH ORDINALITY] [AS t(cols)]`: one function scan with several
/// functions that run in parallel, the shorter ones padded with NULL (PG `addRangeTableEntryForFunction`).
/// Each member contributes its columns in order, then the optional `ordinality` column. Without an alias the
/// range entry is named after the first function; a lone member with an alias names its scalar column
/// after the alias (`chooseScalarFunctionAlias`).
fn bind_rows_from(
    b: &mut Binder,
    args: Vec<FunctionArg>,
    with_ordinality: bool,
    alias: Option<&TableAlias>,
) -> Result<FromItem> {
    // ROWS FROM members carry no name position here; the errors are raised without one.
    let pos: Option<u32> = None;
    if alias.is_some_and(|a| a.columns.iter().any(|c| c.data_type.is_some())) {
        return Err(only_record_error(pos));
    }
    let table_alias: Option<String> = alias.map(|a| b.ident(&a.name));
    let mut first_name: Option<String> = None;
    let mut parts: Vec<(BoundExpr, Vec<RangeColumn>)> = Vec::with_capacity(args.len());
    let mut members = Vec::with_capacity(args.len());
    for arg in args {
        let (func, defs) = rows_from_member(arg)?;
        let split = match (&func.args, defs.is_empty()) {
            (FunctionArguments::List(list), true) => multi_array_unnest_members(&func.name, &list.args),
            _ => None,
        };
        match split {
            Some(split) => {
                for arg in split {
                    members.push(rows_from_member(arg)?);
                }
            }
            None => members.push((func, defs)),
        }
    }
    let nfuncs = members.len();
    for (func, defs) in members {
        let wrapped = match &func.args {
            FunctionArguments::List(list) if is_marker_name(&func.name, crate::parser_from_expr::FROM_EXPR_MARKER) => {
                match list.args.as_slice() {
                    [FunctionArg::Unnamed(FunctionArgExpr::Expr(e))] => Some(e),
                    _ => None,
                }
            }
            _ => None,
        };
        let (name, mut call) = match wrapped {
            // `CAST`, `TRIM`, .. as a member: named as for a lone item of that form.
            Some(e) => {
                let name = super::target::figure_colname(b, e)?;
                (name, super::expr::bind_expr(b, e, ExprCtx::function_in_from())?)
            }
            None => {
                let qn = b.qual(&func.name)?;
                check_database(b, &qn)?;
                (qn.name, expr_func::bind_function_call(b, &func, ExprCtx::function_in_from())?)
            }
        };
        if first_name.is_none() {
            first_name = Some(name.clone());
        }
        let func_oid = match &call.kind {
            ExprKind::FuncCall(fc) => Some(fc.func),
            _ => None,
        };
        let ret = call.ty;
        let outs = function_out_columns(b, func_oid, &call);
        let is_record = ret.oid == oids::RECORD;
        let rowtype = pgarbor_types::registry::base_type(b.env, ret.oid);
    let composite = !is_record && b.env.type_info(rowtype).is_some_and(|t| t.is_composite());
        let defs_pos = defs.first().and_then(|(name, _)| b.pos_span(name.span));
        let columns: Vec<RangeColumn> = if !outs.is_empty() {
            if !defs.is_empty() {
                return Err(unwanted_defs_error(is_record, composite, defs_pos));
            }
            outs.iter()
                .map(|(n, t)| RangeColumn { name: n.clone(), ty: TypeId::of(*t), dropped: false, mark: Default::default() })
                .collect()
        } else if is_record {
            if defs.is_empty() {
                return Err(required_record_error(pos));
            }
            let mut cols = Vec::with_capacity(defs.len());
            for (name, dt) in &defs {
                let col_name = b.ident(name);
                let ty = types::resolve_data_type(b, dt, None)?.id;
                cols.push(RangeColumn { name: col_name, ty, dropped: false, mark: Default::default() });
            }
            describe_json_record(b, &name, &mut call, &cols)?;
            cols
        } else if composite {
            if !defs.is_empty() {
                return Err(unwanted_defs_error(is_record, composite, defs_pos));
            }
            let fields = b
                .env
                .composite_fields(rowtype)
                .ok_or_else(|| PgError::internal(format!("no attributes known for composite type {rowtype}")))?;
            composite_columns(b, rowtype, &fields)
        } else {
            if !defs.is_empty() {
                return Err(unwanted_defs_error(is_record, composite, defs_pos));
            }
            let col_name = single_out_name(b, func_oid).unwrap_or_else(|| match (&table_alias, nfuncs) {
                (Some(a), 1) => a.clone(),
                _ => name.clone(),
            });
            vec![RangeColumn { name: col_name, ty: ret, dropped: false, mark: Default::default() }]
        };
        parts.push((call, columns));
    }
    let counts: Vec<usize> = parts.iter().map(|(_, cols)| cols.len()).collect();
    let mut columns: Vec<RangeColumn> = parts.iter().flat_map(|(_, cols)| cols.iter().cloned()).collect();
    if with_ordinality {
        columns.push(RangeColumn { name: "ordinality".to_string(), ty: TypeId::of(oids::INT8), dropped: false, mark: Default::default() });
    }
    let mut entry = RangeEntry {
        kind: RangeKind::Function { funcs: Vec::new(), with_ordinality },
        alias: table_alias.or(first_name).unwrap_or_else(|| "rows".to_string()),
        columns,
        lateral: true,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    // Each function keeps the names its own columns have (a column definition list or the function's
    // output): a column alias list of the whole ROWS FROM renames the entry's columns only.
    let mut funcs: Vec<RangeFunction> = Vec::with_capacity(parts.len());
    let mut at = 0usize;
    for ((expr, _), n) in parts.into_iter().zip(counts) {
        funcs.push(RangeFunction { expr, columns: entry.columns[at..at + n].to_vec() });
        at += n;
    }
    if let Some(a) = alias {
        apply_column_aliases(b, &mut entry, a)?;
    }
    entry.kind = RangeKind::Function { funcs, with_ordinality };
    register_entry(b, entry)
}

/// Result columns of a function with OUT parameters (builtin `proallargtypes` or a user function's
/// OUT / INOUT / TABLE parameters; PG `build_function_result_tupdesc_t`). Empty when the function has
/// fewer than two output parameters (a single OUT parameter is a scalar result). Polymorphic output
/// types are resolved from the call's actual argument types; unnamed outputs are `columnN`.
pub(super) fn function_out_columns(b: &Binder, func_oid: Option<Oid>, call: &BoundExpr) -> Vec<(String, Oid)> {
    let Some(oid) = func_oid else { return Vec::new() };
    let actual: Vec<Oid> = match &call.kind {
        ExprKind::FuncCall(fc) => fc.args.iter().map(|a| a.ty.oid).collect(),
        _ => Vec::new(),
    };
    let resolved = |ty: Oid, declared_in: &[Oid]| {
        if pgarbor_types::registry::is_polymorphic(ty) && actual.len() == declared_in.len()
            && let Ok(t) = pgarbor_types::resolve::polymorphic::enforce_generic_type_consistency(b.env, &actual, declared_in, ty) {
                return t.1;
            }
        ty
    };
    if oid < 16384 {
        return builtin_proc(oid)
            .map(|p| p.out_columns().into_iter().map(|(n, t)| (n.to_string(), resolved(t, p.arg_types))).collect())
            .unwrap_or_default();
    }
    let Some(f) = b.env.snapshot().function(oid) else { return Vec::new() };
    use pgarbor_catalog::model::ArgMode;
    let outs: Vec<(usize, &pgarbor_catalog::model::FuncArg)> = f
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table))
        .collect();
    if outs.len() < 2 {
        return Vec::new();
    }
    let declared_in: Vec<Oid> = f.in_arg_types();
    outs.iter()
        .enumerate()
        .map(|(i, (_, a))| {
            let ty = resolved(a.type_oid, &declared_in);
            let name = if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() };
            (name, ty)
        })
        .collect()
}

/// The name of a user function's only OUT parameter, when it has one and it is named
/// (PG `get_func_result_name`).
fn single_out_name(b: &Binder, func_oid: Option<Oid>) -> Option<String> {
    use pgarbor_catalog::model::ArgMode;
    let f = b.env.snapshot().function(func_oid.filter(|&oid| oid >= 16384)?)?;
    let mut outs = f.args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut | ArgMode::Table));
    match (outs.next(), outs.next()) {
        (Some(a), None) if !a.name.is_empty() => Some(a.name.clone()),
        _ => None,
    }
}

/// `pgarbor_table_at`: the columns of the table on that branch. The call is rewritten to carry them,
/// so that execution can refuse a table that changed after planning.
fn branch_table_columns(b: &Binder, call: &mut BoundExpr) -> Result<Option<Vec<RangeColumn>>> {
    use pgarbor_catalog::branch_read::{relation_shape, resolve_on_branch};
    use pgarbor_types::catalog_data::{TABLE_AT_OID, TABLE_AT_SHAPED_OID};
    let ExprKind::FuncCall(fc) = &mut call.kind else { return Ok(None) };
    if fc.func != TABLE_AT_OID && fc.func != TABLE_AT_SHAPED_OID {
        return Ok(None);
    }
    let text = |arg: Option<&BoundExpr>| match arg.map(|a| &a.kind) {
        Some(ExprKind::Const(pgarbor_types::Datum::Text(s))) => Ok(s.clone()),
        _ => Err(PgError::unimplemented("feat-sql", "pgarbor_table_at with arguments that are not literal text")),
    };
    let branch = text(fc.args.first())?;
    let table = text(fc.args.get(1))?;
    let Some(catalogs) = b.env.branch_catalogs() else {
        return Err(PgError::unimplemented("feat-sql", "reading other branches without a database"));
    };
    let (branch_id, other) = catalogs.env(&branch)?;
    let rel = resolve_on_branch(b.env, &other, &branch, &table)?;
    if fc.func == TABLE_AT_OID {
        let Some(table_arg) = fc.args.get_mut(1) else { return Ok(None) };
        let schema = other.snapshot().namespace(rel.namespace).ok_or_else(|| PgError::internal("namespace of branch relation not found"))?;
        let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
        let qualified = format!("{}.{}", quote(&schema.name), quote(&rel.name));
        let mut shape = table_arg.clone();
        table_arg.kind = ExprKind::Const(pgarbor_types::Datum::Text(qualified));
        shape.kind = ExprKind::Const(pgarbor_types::Datum::Text(relation_shape(branch_id, &rel)));
        fc.args.push(shape);
        fc.func = TABLE_AT_SHAPED_OID;
    }
    let columns = rel.columns.iter().filter(|c| !c.dropped);
    Ok(Some(columns.map(|c| RangeColumn { name: c.name.clone(), ty: c.type_id, dropped: false, mark: Default::default() }).collect()))
}

/// The JSON record functions read the wanted columns from their result type, so a column definition
/// list becomes the call's record shape.
fn describe_json_record(b: &Binder, name: &str, call: &mut BoundExpr, columns: &[RangeColumn]) -> Result<()> {
    let suffixes = ["_to_record", "_to_recordset", "_populate_record", "_populate_recordset"];
    if call.ty.oid == oids::RECORD && suffixes.iter().any(|suffix| name.ends_with(suffix)) {
        let columns = columns.iter().map(|c| (c.name.clone(), c.ty));
        call.ty = pgarbor_types::TypeEnv::record_shapes(b.env).named_record_type(columns)?;
    }
    Ok(())
}

fn only_record_error(pos: Option<u32>) -> PgError {
    let mut e = PgError::new(
        SqlState::SYNTAX_ERROR,
        "a column definition list is only allowed for functions returning \"record\"",
    );
    e.position = pos;
    e
}

/// PG `addRangeTableEntryForFunction`: why a function that does not return a bare `record` cannot take
/// a column definition list.
fn unwanted_defs_error(is_record: bool, composite: bool, pos: Option<u32>) -> PgError {
    let what = if composite {
        "redundant for a function returning a named composite type"
    } else if is_record {
        "redundant for a function with OUT parameters"
    } else {
        return only_record_error(pos);
    };
    let mut e = PgError::new(SqlState::SYNTAX_ERROR, format!("a column definition list is {what}"));
    e.position = pos;
    e
}

fn required_record_error(pos: Option<u32>) -> PgError {
    let mut e = PgError::new(
        SqlState::SYNTAX_ERROR,
        "a column definition list is required for functions returning \"record\"",
    );
    e.position = pos;
    e
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::binder::scope::{QueryScope, ScopeKind};
    use crate::source::SourceMap;
    use pgarbor_catalog::testing;
    use pgarbor_types::context::IoConfig;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    /// The first FROM factor of a single SELECT statement.
    fn first_from(sql: &str) -> TableFactor {
        let stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL parses");
        match stmts.into_iter().next() {
            Some(Statement::Query(q)) => match *q.body {
                SetExpr::Select(sel) => sel.from.into_iter().next().expect("one FROM item").relation,
                _ => panic!("expected a plain SELECT"),
            },
            _ => panic!("expected a query"),
        }
    }

    /// Virtual system views (`information_schema.columns`) bind through their producer; their stored
    /// definition (which uses `a.*` function arguments) is never expanded.
    #[test]
    fn virtual_system_view_binds_without_expansion() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let rel = env.resolve_relation(Some("information_schema"), "columns").expect("columns view");
        assert!(rel.is_virtual());
        let raw = crate::parser::parse("SELECT table_name FROM information_schema.columns").expect("parse");
        crate::binder::bind(&raw[0], &ctx_for(&env)).expect("binds");
    }

    fn ctx_for(env: &CatalogEnv) -> BindContext<'_> {
        BindContext {
            env,
            session: BindSession { database: "pgarbor".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        }
    }

    #[test]
    fn lateral_hint_requires_an_eligible_from_reference() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        for (sql, expect_hint) in [
            ("SELECT * FROM (SELECT 1 AS x) a, (SELECT a.x) b", true),
            ("SELECT * FROM (SELECT 1 AS x) a JOIN (SELECT a.*) b ON true", true),
            ("SELECT * FROM (SELECT 1 AS x) a RIGHT JOIN (SELECT a.x) b ON true", false),
            ("SELECT * FROM (SELECT 1 AS x) a FULL JOIN LATERAL (SELECT a.x) b ON true", false),
            ("SELECT * FROM (SELECT 1 AS x) a, (SELECT missing.x) b", false),
            ("SELECT * FROM pg_catalog.pg_class, (SELECT wrong.pg_class.oid) b", true),
            ("SELECT * FROM pg_catalog.pg_class AS a, (SELECT pg_class.oid) b", true),
            ("SELECT * FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b JOIN (SELECT 3 AS z) c ON a.x = c.z", false),
        ] {
            let raw = crate::parser::parse(sql).expect("parse");
            let Err(error) = crate::binder::bind(&raw[0], &ctx) else {
                panic!("{sql} must fail to bind");
            };
            let hint = "To reference that table, you must mark this subquery with LATERAL.";
            assert_eq!(error.hint.as_deref() == Some(hint), expect_hint, "{sql}: {error:?}");
            if expect_hint {
                assert_eq!(error.sqlstate, SqlState::UNDEFINED_TABLE);
                let table = if sql.contains("pg_class") { "pg_class" } else { "a" };
                assert_eq!(error.message, format!("invalid reference to FROM-clause entry for table \"{table}\""));
            }
        }
    }

    #[test]
    fn lateral_derived_table_respects_join_side_visibility() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        for kind in ["LEFT", "RIGHT", "FULL"] {
            for rhs in [
                "LATERAL (SELECT a.x AS z) c",
                "((SELECT 2 AS y) b CROSS JOIN LATERAL (SELECT a.x + b.y AS z) c)",
            ] {
                let sql = format!("SELECT c.z FROM (SELECT 1 AS x) a {kind} JOIN {rhs} ON true");
                let raw = crate::parser::parse(&sql).expect("parse");
                let result = crate::binder::bind(&raw[0], &ctx);
                if kind == "LEFT" {
                    assert!(result.is_ok(), "{sql} must bind");
                } else {
                    let Err(error) = result else { panic!("{sql} cannot reference a across the join") };
                    assert!(error.message.contains("table \"a\""), "{error:?}");
                }
            }
        }
    }

    #[test]
    fn lateral_derived_table_can_reference_an_earlier_comma_item_inside_full_join() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let raw = crate::parser::parse(
            "SELECT c.z FROM (SELECT 1 AS x) a, (SELECT 2 AS y) b FULL JOIN LATERAL (SELECT a.x AS z) c ON true",
        )
        .expect("parse");
        assert!(crate::binder::bind(&raw[0], &ctx_for(&env)).is_ok());
    }

    fn col(name: &str) -> RangeColumn {
        RangeColumn { name: name.to_string(), ty: TypeId::of(oids::INT4), dropped: false, mark: Default::default() }
    }

    fn dropped(name: &str) -> RangeColumn {
        RangeColumn { name: name.to_string(), ty: TypeId::of(oids::INT4), dropped: true, mark: Default::default() }
    }

    fn entry_with(columns: Vec<RangeColumn>) -> RangeEntry {
        RangeEntry {
            kind: RangeKind::Function { funcs: Vec::new(), with_ordinality: false },
            alias: "t".to_string(),
            columns,
            lateral: false,
            visible: true,
            written_alias: false,
            access: AccessNeeded::default(),
        }
    }

    #[test]
    fn column_alias_list_skips_dropped_slots() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        let src = SourceMap::new("");
        let mut b = Binder::new(&ctx, &src);
        let mut entry = entry_with(vec![dropped("gone"), col("c1"), col("c2")]);
        let alias = match first_from("SELECT * FROM t AS t(x, y)") {
            TableFactor::Table { alias: Some(a), .. } => a,
            _ => panic!("expected aliased table"),
        };
        apply_column_aliases(&mut b, &mut entry, &alias).expect("aliases apply");
        let names: Vec<&str> = entry.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["gone", "x", "y"]);
    }

    #[test]
    fn too_many_column_aliases_is_42p10() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        let src = SourceMap::new("");
        let mut b = Binder::new(&ctx, &src);
        let mut entry = entry_with(vec![dropped("gone"), col("c1"), col("c2")]);
        let alias = match first_from("SELECT * FROM t AS t(x, y, z)") {
            TableFactor::Table { alias: Some(a), .. } => a,
            _ => panic!("expected aliased table"),
        };
        let e = apply_column_aliases(&mut b, &mut entry, &alias).expect_err("too many aliases");
        assert_eq!(e.sqlstate, SqlState::INVALID_COLUMN_REFERENCE);
        assert_eq!(e.message, "table \"t\" has 2 columns available but 3 columns specified");
    }

    #[test]
    fn missing_relation_is_42p01_at_name() {
        let sql = "SELECT * FROM nope";
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        let src = SourceMap::new(sql);
        let mut b = Binder::new(&ctx, &src);
        let tf = first_from(sql);
        let e = bind_table_factor(&mut b, &tf, true).expect_err("nope does not exist");
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_TABLE);
        assert_eq!(e.message, "relation \"nope\" does not exist");
        assert_eq!(e.position, Some(15));
    }

    #[test]
    fn catalog_relation_entry_names_schema_and_relation() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let rel = env.resolve_relation(Some("pg_catalog"), "pg_class").expect("pg_class exists");
        let ctx = ctx_for(&env);
        let src = SourceMap::new("");
        let b = Binder::new(&ctx, &src);
        let entry = relation_range_entry(&b, rel, None, false).expect("entry builds");
        assert_eq!(entry.alias, "pg_class");
        assert!(!entry.columns.is_empty());
        match &entry.kind {
            RangeKind::Relation { schema, name, .. } => {
                assert_eq!(schema.as_str(), "pg_catalog");
                assert_eq!(name.as_str(), "pg_class");
            }
            other => panic!("expected a relation entry, got {other:?}"),
        }
    }

    #[test]
    fn aliased_relation_registers_range_entry_and_namespace() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        let sql = "SELECT * FROM pg_catalog.pg_class AS c";
        let src = SourceMap::new(sql);
        let mut b = Binder::new(&ctx, &src);
        b.scopes.push(QueryScope::new(ScopeKind::Select));
        let tf = first_from(sql);
        let item = bind_table_factor(&mut b, &tf, true).expect("binds");
        assert_eq!(item, FromItem::Range(1));
        assert_eq!(b.scope().expect("scope").range_table[0].alias, "c");
    }

    #[test]
    fn scalar_set_returning_function_is_named_after_alias() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);
        let sql = "SELECT * FROM generate_series(1, 3) g";
        let src = SourceMap::new(sql);
        let mut b = Binder::new(&ctx, &src);
        b.scopes.push(QueryScope::new(ScopeKind::Select));
        let tf = first_from(sql);
        bind_table_factor(&mut b, &tf, true).expect("binds");
        let entry = &b.scope().expect("scope").range_table[0];
        assert_eq!(entry.columns.len(), 1);
        assert_eq!(entry.columns[0].name, "g");
        assert_eq!(entry.columns[0].ty, TypeId::of(oids::INT4));
    }

    #[test]
    fn nested_join_defers_outer_alias_conflict_for_lateral_ambiguity() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);

        for sql in [
            "SELECT * FROM pg_catalog.pg_class x CROSS JOIN (pg_catalog.pg_type x CROSS JOIN LATERAL (SELECT x.oid) ss)",
            "SELECT * FROM pg_catalog.pg_class x, (pg_catalog.pg_type x CROSS JOIN LATERAL (SELECT x.oid) ss)",
        ] {
            let raw = crate::parser::parse_one(sql).expect("parse");
            let err = crate::binder::bind(&raw, &ctx).expect_err("ambiguous x");
            assert_eq!(err.sqlstate.code(), "42P09", "{sql}: {err:?}");
            assert_eq!(err.message, "table reference \"x\" is ambiguous", "{sql}");
            assert!(err.position.is_some(), "{sql}: expected position");
        }

        for sql in [
            "SELECT * FROM pg_catalog.pg_class x CROSS JOIN (pg_catalog.pg_type x CROSS JOIN pg_catalog.pg_proc y)",
            "SELECT * FROM pg_catalog.pg_class x, (pg_catalog.pg_type x CROSS JOIN pg_catalog.pg_proc y)",
        ] {
            let raw = crate::parser::parse_one(sql).expect("parse");
            let err = crate::binder::bind(&raw, &ctx).expect_err("duplicate x");
            assert_eq!(err.sqlstate, SqlState::DUPLICATE_ALIAS, "{sql}: {err:?}");
            assert_eq!(err.message, "table name \"x\" specified more than once", "{sql}");
        }
    }

    #[test]
    fn tablesample_allows_system_catalog_tables_but_rejects_system_views() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = ctx_for(&env);

        let raw = crate::parser::parse_one("SELECT * FROM pg_class TABLESAMPLE SYSTEM(10)").expect("parse");
        crate::binder::bind(&raw, &ctx).expect("pg_class TABLESAMPLE binds");

        let raw = crate::parser::parse_one("SELECT * FROM pg_tables TABLESAMPLE SYSTEM(10)").expect("parse");
        let err = crate::binder::bind(&raw, &ctx).expect_err("pg_tables TABLESAMPLE rejected");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "TABLESAMPLE clause can only be applied to tables and materialized views");
    }
}
