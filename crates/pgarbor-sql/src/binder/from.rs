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
use pgarbor_catalog::model::RelShape;
use pgarbor_catalog::snapshot::UserTypeRef;
use pgarbor_catalog::Relation;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::context::CompositeField;
use pgarbor_types::TypeId;
use sqlparser::ast::{
    Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart, Query, TableAlias,
    TableFactor, TableWithJoins, Expr,
};

use super::context::Binder;
use super::{join, scope, virtual_wrap};
use crate::diag;
use crate::ir::{
    AccessNeeded, ColumnMark, FromItem, OutputColumn, RangeColumn, RangeEntry, RangeKind,
};
use crate::names::QualName;

#[path = "from_table.rs"]
mod from_table;
#[path = "from_func.rs"]
mod from_func;
#[path = "from_rows.rs"]
mod from_rows;
#[cfg(test)]
#[path = "from_tests.rs"]
mod tests;

pub(super) use from_func::function_out_columns;
pub(super) use from_table::bind_view_query;
use from_func::{bind_function_factor, bind_table_function};
use from_table::{bind_derived, bind_named_table, bind_tablesample, tablesample_hints};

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
            let clause = tablesample_hints(b, with_hints);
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
                        let value = value_function_expr(name, keyword);
                        let item_name = crate::binder::target::figure_colname(b, &value)?;
                        let call = crate::binder::expr::bind_expr(b, &value, super::context::ExprCtx::function_in_from())?;
                        return self::from_func::wrap_expr_factor(b, item_name, call, *with_ordinality, alias.as_ref());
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
