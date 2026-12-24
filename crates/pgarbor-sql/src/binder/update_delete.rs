//! UPDATE and DELETE (SQL-28), plus the pieces INSERT/ON CONFLICT share: SET assignments and
//! RETURNING. PG references: `analyze.c` (`transformUpdateStmt`, `transformDeleteStmt`,
//! `transformUpdateTargetList`, `transformReturningList`), `parse_target.c`
//! (`transformAssignedExpr`, `transformAssignmentIndirection`, `checkInsertTargets`,
//! `ExpandRowReference`), `rewriteHandler.c` (generated/identity rules).
//!
//! ## UPDATE (`bind_update`, sqlparser `Update { table, assignments, from, selection, returning, .. }`)
//! 1. Reject MySQL/other options: `or`, `order_by`, `limit`, `output`, multi-table `table` with joins
//!    (`UPDATE a JOIN b ...` is MySQL: 42601).
//! 2. `ScopeKind::Update`; target from `table.relation` (`TableFactor::Table { name, alias }`) via
//!    `target_table::open_target_table(.., DmlKind::Update, false)`.
//! 3. `FROM a, b JOIN c ...` (`UpdateTableFromKind::AfterSet`/`BeforeSet`): `from::bind_from_clause`
//!    items follow the target in the range table; the target is visible to the FROM items only through
//!    LATERAL? (PG: not at all; sub-selects in FROM cannot reference the target).
//! 4. `SET` assignments: [`bind_assignments`]. WHERE: `bind_boolean(.., ExprCtx::where_(), "WHERE")`
//!    (`WHERE CURRENT OF cursor`: 0A000). RETURNING: [`bind_returning`].
//! 5. Result `BoundStatement::Update(Box<BoundUpdate { target, target_rt: 1, range_table, ctes, from,
//!    assignments, where_, returning }>)`.
//!
//! ## DELETE (`bind_delete`, sqlparser `Delete { from: FromTable, using, selection, returning, .. }`)
//! `tables` (MySQL multi-table) non-empty -> 42601. Target = the single `FromTable::WithFromKeyword`
//! item; `USING a, b` -> like UPDATE's FROM. `BoundStatement::Delete(..)`.
//!
//! ## Assignments ([`bind_assignments`])
//! * `SET col = expr`: column resolved against the TARGET (42703 `column "x" of relation "t" does not
//!   exist`, `diag::column_of_relation_missing`). A qualified target `SET t.c = 1` parses as column `t`
//!   with a field/subscript indirection (oracle): 42703 `column "t" of relation "t" does not exist` with
//!   HINT `SET target columns cannot be qualified with the relation name.`, position at `t`.
//! * `expr` bound with `ExprCtx::update_set()`; `DEFAULT` keyword -> `SetToDefault{attnum}`; coerced with
//!   `coerce::coerce_assignment`.
//! * `SET (a, b) = (e1, e2)` -> `Assignment { targets: [a, b], value: Row([e1', e2']) }` each coerced;
//!   `SET (a, b) = (SELECT x, y ...)` -> `value: SubLink{Row}` with the sub-query's projection coerced;
//!   `SET (a, b) = ROW(..)` same as the first; arity mismatch 42601 `number of columns does not match
//!   number of values`.
//! * Duplicate targets in one statement: 42601 `multiple assignments to same column "x"`
//!   (`diag::multiple_assignments`; no position in PG's output).
//! * Generated column target: 428C9 `column "g" can only be updated to DEFAULT` DETAIL `Column "g" is a
//!   generated column.`; identity ALWAYS: 428C9 `column "id" can only be updated to DEFAULT` DETAIL
//!   `Column "id" is an identity column defined as GENERATED ALWAYS.`.
//! * Marks `access.update_cols` (and `select_cols` for referenced columns).
//!
//! ## RETURNING ([`bind_returning`])
//! `Vec<SelectItem>` bound in the DML scope with `target::bind_target_list(.., ExprCtx::returning())`:
//! `*` expands the target's columns (and FROM columns for UPDATE/DELETE: `RETURNING *` includes the
//! FROM/USING tables' columns too); aggregates/windows/SRFs are errors (42803 `aggregate functions
//! are not allowed in RETURNING`, 0A000 SRF); unknown-typed outputs resolved to text. Empty -> `vec![]`.
use pgarbor_catalog::model::IdentityKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::{
    TableWithJoins,
    Assignment, AssignmentTarget, Delete, Expr, FromTable, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    Ident, ObjectName, ObjectNamePart, Query, Spanned, TableFactor, Update, UpdateTableFromKind,
};

use super::coerce::{coerce_assignment, record_to_composite_error};
use super::insert_target;
use super::values::Indirect;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::{bind_arg, bind_boolean};
use super::expr_sublink::bind_nested_query;
use super::from::bind_from_clause;
use super::virtual_wrap;
use super::returning::{bind_returning, BoundReturning};
use super::scope::{mark_access, AccessKind, QueryScope, ScopeKind};
use super::target_table::{open_target_table, DmlKind};
use crate::diag;
use crate::ir::{
    FromItem,
    AssignTarget, Assignment as BoundAssignment, BoundDelete, BoundExpr, BoundStatement, BoundUpdate, DistinctSpec, ExprKind, QueryBody,
    RangeEntry, RowExpr, SubLink, SubLinkKind, TargetColumn, TargetTable,
};

/// SQLSTATE 428C9 `generated_always` (PG `ERRCODE_GENERATED_ALWAYS`).
const GENERATED_ALWAYS: SqlState = SqlState(*b"428C9");

/// Bind an UPDATE statement (module docs).
pub fn bind_update(b: &mut Binder, u: &Update) -> Result<BoundStatement> {
    if u.or.is_some() {
        return Err(clause_error(b, b.pos(u), "OR"));
    }
    if !u.order_by.is_empty() {
        return Err(clause_error(b, b.pos(u), "ORDER"));
    }
    if u.limit.is_some() {
        return Err(clause_error(b, b.pos(u), "LIMIT"));
    }
    if u.output.is_some() {
        return Err(clause_error(b, b.pos(u), "OUTPUT"));
    }
    if !u.table.joins.is_empty() {
        return Err(clause_error(b, b.pos(u), "JOIN"));
    }
    if let Some(UpdateTableFromKind::BeforeSet(_)) = &u.from {
        return Err(syntax_at("FROM"));
    }
    let (name, alias) = plain_table_target(&u.table.relation)?;
    b.scopes.push(QueryScope::new(ScopeKind::Update));
    let result = bind_update_in_scope(b, u, name, alias);
    b.scopes.pop();
    result
}

/// Bind a DELETE statement (module docs).
pub fn bind_delete(b: &mut Binder, d: &Delete) -> Result<BoundStatement> {
    if !d.tables.is_empty() {
        return Err(syntax_at("FROM"));
    }
    let items = match &d.from {
        FromTable::WithFromKeyword(items) => items,
        FromTable::WithoutKeyword(_) => return Err(syntax_at("DELETE")),
    };
    let only = match items.as_slice() {
        [only] => only,
        [_, _, ..] => return Err(syntax_at(",")),
        [] => return Err(syntax_at("FROM")),
    };
    if !only.joins.is_empty() {
        return Err(clause_error(b, b.pos(d), "JOIN"));
    }
    if !d.order_by.is_empty() {
        return Err(clause_error(b, b.pos(d), "ORDER"));
    }
    if d.limit.is_some() {
        return Err(clause_error(b, b.pos(d), "LIMIT"));
    }
    if d.output.is_some() {
        return Err(clause_error(b, b.pos(d), "OUTPUT"));
    }
    let (name, alias) = plain_table_target(&only.relation)?;
    b.scopes.push(QueryScope::new(ScopeKind::Delete));
    let result = bind_delete_in_scope(b, d, name, alias);
    b.scopes.pop();
    result
}

/// Bind `SET` assignments against `target` (range-table index `target_rt` of the current scope);
/// shared by UPDATE and ON CONFLICT DO UPDATE.
pub fn bind_assignments(b: &mut Binder, assignments: &[Assignment], target: &TargetTable, target_rt: u32) -> Result<Vec<BoundAssignment>> {
    let mut seen: Vec<i16> = Vec::with_capacity(assignments.len());
    let mut out: Vec<BoundAssignment> = Vec::with_capacity(assignments.len());
    // Columns assigned element by element: (attnum, position of its assignment in `out`).
    let mut subscripted: Vec<(i16, usize)> = Vec::new();
    for a in assignments {
        match &a.target {
            AssignmentTarget::ColumnName(name) if is_indirected_target(b, name, target) => {
                let at = subscripted.len();
                super::subscript_assign::bind(b, name, &a.value, target, target_rt, &mut seen, &mut subscripted, &mut out)?;
                if let Some(&(attnum, _)) = subscripted.get(at) {
                    mark_update(b, target_rt, attnum)?;
                }
            }
            AssignmentTarget::ColumnName(name) => {
                let col = resolve_set_column(b, target, target_rt, name)?;
                // A stored rule action keeps a repeated column: PG raises it when the action runs.
                if !b.storing_definition {
                    claim(&mut seen, &col)?;
                }
                let is_default = is_default_keyword(&a.value);
                let value = bind_set_value(b, &a.value, &col)?;
                check_default_only(&col, is_default)?;
                mark_update(b, target_rt, col.attnum)?;
                out.push(BoundAssignment { targets: vec![col.assign_target()], value });
            }
            AssignmentTarget::Tuple(names)
                if names.iter().any(|n| is_indirected_target(b, n, target) || matches!(super::insert_target::written_entry(n), Ok(Some(_)))) =>
            {
                let (before, at) = (out.len(), seen.len());
                super::subscript_assign::bind_tuple(b, names, a, target, target_rt, &mut seen, &mut subscripted, &mut out)?;
                let mut assigned: Vec<i16> = seen.get(at..).unwrap_or_default().to_vec();
                assigned.extend(out.iter().skip(before).flat_map(|a| a.targets.iter().map(|t| t.attnum)));
                for attnum in assigned {
                    mark_update(b, target_rt, attnum)?;
                }
            }
            AssignmentTarget::Tuple(names) => {
                let mut cols: Vec<SetCol> = Vec::with_capacity(names.len());
                for n in names {
                    let col = resolve_set_column(b, target, target_rt, n)?;
                    if !b.storing_definition {
                        claim(&mut seen, &col)?;
                    }
                    cols.push(col);
                }
                let value = bind_multi_source(b, a, &cols)?;
                for col in &cols {
                    mark_update(b, target_rt, col.attnum)?;
                }
                out.push(BoundAssignment { targets: cols.iter().map(SetCol::assign_target).collect(), value });
            }
        }
    }
    super::subscript_assign::finish(b, &subscripted, target, &mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Statement bodies (run with the DML scope already pushed; the caller pops it)
// ---------------------------------------------------------------------------------------------

/// The WHERE clause of UPDATE or DELETE: a condition, or `CURRENT OF cursor` (PG `transformCurrentOfExpr`).
/// In PL/pgSQL the cursor may be a `refcursor` variable, which holds the cursor's name.
fn bind_where(b: &mut Binder, e: &Expr, target_rt: u32, target: &ObjectName) -> Result<BoundExpr> {
    let Some(cursor) = current_of_cursor(e) else {
        return bind_boolean(b, e, ExprCtx::where_(), "WHERE");
    };
    if super::target_table::names_view(b, target)? {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "WHERE CURRENT OF on a view is not implemented"));
    }
    let name = b.ident(cursor);
    let variable = super::plhook::resolve_with_hook(b.src, &[], &name, None, || Ok(None))?;
    let cursor = match variable {
        Some(v) if v.ty.oid == oids::REFCURSOR => v,
        _ => BoundExpr::constant(pgarbor_types::Datum::Text(name.as_str().into()), TypeId::TEXT),
    };
    let args = vec![
        cursor,
        BoundExpr::column(0, target_rt, super::scope::TABLEOID_ATTNUM, TypeId::OID),
        BoundExpr::column(0, target_rt, super::scope::ROWID_ATTNUM, TypeId::TID),
    ];
    Ok(BoundExpr::new(ExprKind::CurrentOf(args), TypeId::BOOL))
}

/// The cursor of a marked `WHERE CURRENT OF` (`parser::CURRENT_OF_MARKER`).
fn current_of_cursor(e: &Expr) -> Option<&Ident> {
    let Expr::Function(f) = e else { return None };
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return None };
    if id.value != crate::parser::CURRENT_OF_MARKER {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(cursor)))] => Some(cursor),
        _ => None,
    }
}

/// The FROM or USING items of an UPDATE or DELETE, which cannot read the target table (PG `transformUpdateStmt`).
fn bind_beside_target(b: &mut Binder, items: &[TableWithJoins]) -> Result<Vec<FromItem>> {
    let target = b.scope()?.namespace.len();
    let hide = |b: &mut Binder, hidden: bool| -> Result<()> {
        for item in b.scope_mut()?.namespace.iter_mut().take(target) {
            item.lateral_only = hidden;
            item.lateral_ok = !hidden;
        }
        Ok(())
    };
    hide(b, true)?;
    virtual_wrap::allow_beside_target(b, true)?;
    let from = bind_from_clause(b, items)?;
    virtual_wrap::allow_beside_target(b, false)?;
    hide(b, false)?;
    Ok(from)
}

fn bind_update_in_scope(b: &mut Binder, u: &Update, name: &ObjectName, alias: Option<&Ident>) -> Result<BoundStatement> {
    let (mut target, target_rt) = open_target_table(b, name, alias, DmlKind::Update, false)?;
    // `open_target_table` already put the target in the namespace (SET, WHERE, RETURNING); FROM items follow.
    let from = match &u.from {
        Some(UpdateTableFromKind::BeforeSet(items)) | Some(UpdateTableFromKind::AfterSet(items)) => bind_beside_target(b, items)?,
        None => Vec::new(),
    };
    let assignments = bind_assignments(b, &u.assignments, &target, target_rt)?;
    super::target_table::bind_update_defaults(b, &mut target, &assignments)?;
    let where_ = match &u.selection {
        Some(e) => Some(bind_where(b, e, target_rt, name)?),
        None => None,
    };
    let returning = bind_returning(b, u.returning.as_deref(), target_rt)?;
    let expansions = virtual_wrap::wrap_marked(b)?;
    let range_table = std::mem::take(&mut b.scope_mut()?.range_table);
    let BoundReturning { items: returning, old_rt, new_rt } = returning;
    let mut upd =
        BoundUpdate { target, target_rt, policies: Vec::new(), range_table, ctes: Vec::new(), from, assignments, where_, returning, old_rt, new_rt };
    virtual_wrap::expand_update(&mut upd, &expansions)?;
    if b.storing_definition {
        return Ok(BoundStatement::Update(Box::new(upd)));
    }
    if upd.target.kind == pgarbor_catalog::model::RelKind::View {
        let env = b.env;
        if !env.snapshot().relation(upd.target.oid).is_some_and(|r| super::rule_rewrite::takes_view_as_written(b, r, DmlKind::Update)) {
            super::view_dml::rewrite_update(b, &mut upd)?;
        }
        super::rule_rewrite::read_triggered_view(b, upd.target.oid, DmlKind::Update, &mut upd.range_table, upd.target_rt)?;
    }
    let policies = apply_rls(b, &mut upd.target, upd.target_rt, &upd.range_table, super::rls::RlsCmd::Update)?;
    upd.policies.splice(0..0, policies);
    Ok(BoundStatement::Update(Box::new(upd)))
}

fn bind_delete_in_scope(b: &mut Binder, d: &Delete, name: &ObjectName, alias: Option<&Ident>) -> Result<BoundStatement> {
    let (target, target_rt) = open_target_table(b, name, alias, DmlKind::Delete, false)?;
    let using = match &d.using {
        Some(items) => bind_beside_target(b, items)?,
        None => Vec::new(),
    };
    let where_ = match &d.selection {
        Some(e) => Some(bind_where(b, e, target_rt, name)?),
        None => None,
    };
    let returning = bind_returning(b, d.returning.as_deref(), target_rt)?;
    let expansions = virtual_wrap::wrap_marked(b)?;
    let range_table = std::mem::take(&mut b.scope_mut()?.range_table);
    let BoundReturning { items: returning, old_rt, new_rt } = returning;
    let mut del = BoundDelete { target, target_rt, policies: Vec::new(), range_table, ctes: Vec::new(), using, where_, returning, old_rt, new_rt };
    virtual_wrap::expand_delete(&mut del, &expansions)?;
    if b.storing_definition {
        return Ok(BoundStatement::Delete(Box::new(del)));
    }
    if del.target.kind == pgarbor_catalog::model::RelKind::View {
        let env = b.env;
        if !env.snapshot().relation(del.target.oid).is_some_and(|r| super::rule_rewrite::takes_view_as_written(b, r, DmlKind::Delete)) {
            super::view_dml::rewrite_delete(b, &mut del)?;
        }
        super::rule_rewrite::read_triggered_view(b, del.target.oid, DmlKind::Delete, &mut del.range_table, del.target_rt)?;
    }
    let policies = apply_rls(b, &mut del.target, del.target_rt, &del.range_table, super::rls::RlsCmd::Delete)?;
    del.policies.splice(0..0, policies);
    Ok(BoundStatement::Delete(Box::new(del)))
}

/// A policy qual bound over rt 1, moved to the target's range-table index.
pub(super) fn over_target(e: BoundExpr, target_rt: u32) -> Result<BoundExpr> {
    if target_rt == 1 {
        return Ok(e);
    }
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &x.kind {
            if c.levels_up == 0 && c.rt_index == 1 {
                return Ok(BoundExpr::column(0, target_rt, c.attnum, x.ty));
            }
        }
        Ok(x)
    })
}

/// Privileges on what an UPDATE/DELETE reads of its target, and its row-level security (binder::rls): the
/// policy quals, one for each security level; UPDATE also gets its WITH CHECK options.
fn apply_rls(
    b: &mut Binder,
    target: &mut TargetTable,
    target_rt: u32,
    range_table: &[RangeEntry],
    cmd: super::rls::RlsCmd,
) -> Result<Vec<BoundExpr>> {
    let entry = range_table.get((target_rt as usize).saturating_sub(1));
    super::target_table::require_reads(target, entry);
    let env = b.env;
    let Some(rel) = env.snapshot().relation(target.oid) else { return Ok(Vec::new()) };
    let reads = entry.is_some_and(|e| e.access.select);
    let (quals, wco) = b.with_check_as(target.check_as, |b| {
        let quals = super::rls::target_quals(b, rel, cmd, reads)?;
        let wco = if cmd == super::rls::RlsCmd::Update { super::rls::target_wcos(b, rel, cmd, reads)? } else { Vec::new() };
        Ok((quals, wco))
    })?;
    target.wco.splice(0..0, wco);
    quals.into_iter().map(|q| over_target(q, target_rt)).collect()
}

// ---------------------------------------------------------------------------------------------
// Assignment helpers
// ---------------------------------------------------------------------------------------------

/// A resolved SET target column (non-dropped column of the DML target).
#[derive(Clone, Debug)]
pub(super) struct SetCol {
    pub(super) attnum: i16,
    pub(super) name: String,
    pub(super) ty: TypeId,
    /// `GENERATED ALWAYS AS (..) STORED` column: only DEFAULT may be assigned.
    generated: bool,
    /// `GENERATED ALWAYS AS IDENTITY` column: only DEFAULT may be assigned.
    identity_always: bool,
}

impl SetCol {
    fn from_target(c: &TargetColumn) -> SetCol {
        SetCol {
            attnum: c.attnum,
            name: c.name.clone(),
            ty: c.ty,
            generated: c.generated.is_some(),
            identity_always: matches!(c.identity, Some(IdentityKind::Always)),
        }
    }

    pub(super) fn assign_target(&self) -> AssignTarget {
        AssignTarget { attnum: self.attnum, name: self.name.clone(), ty: self.ty }
    }
}

pub(super) fn is_subscript_target(name: &ObjectName) -> bool {
    matches!(
        name.0.last(),
        Some(ObjectNamePart::Identifier(id)) if id.value == crate::parser::SUBSCRIPT_TARGET_MARKER
    )
}

/// A marked subscripted target, or `SET col.field = ..` on a column of the target.
pub(super) fn is_indirected_target(b: &mut Binder, name: &ObjectName, target: &TargetTable) -> bool {
    is_subscript_target(name)
        || (name.0.len() > 1
            && name.0.first().and_then(ObjectNamePart::as_ident).is_some_and(|first| {
                let col = b.ident(first);
                target.live_columns().any(|c| c.name == col)
            }))
}

/// Resolve one SET target name against the DML target (PG `transformUpdateTargetList`).
/// The first identifier is the column; further identifiers are indirection (`SET t.c = 1` names
/// column `t`, which does not exist: 42703 with the qualified-name HINT when `t` is the target alias).
pub(super) fn resolve_set_column(b: &mut Binder, target: &TargetTable, target_rt: u32, name: &ObjectName) -> Result<SetCol> {
    let pos = b.pos(name);
    let mut idents: Vec<&Ident> = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(id) => idents.push(id),
            _ => return Err(diag::syntax("syntax error", pos)),
        }
    }
    let first: &Ident = match idents.first().copied() {
        Some(first) => first,
        None => return Err(diag::syntax("syntax error", pos)),
    };
    let col = b.ident(first);
    let has_indirection = idents.len() > 1;
    if !has_indirection {
        return match target.live_columns().find(|c| c.name == col) {
            Some(c) => Ok(SetCol::from_target(c)),
            // A system column is a real attribute of the relation, so PG reports it as unassignable
            // (`transformAssignedExpr`) rather than as a missing column.
            None if pgarbor_catalog::ddl::common::is_system_column_name(&col) => Err(diag::with_position(
                PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot assign to system column \"{col}\"")),
                pos,
            )),
            None => Err(diag::column_of_relation_missing(&col, &target.name, pos)),
        };
    }
    // Qualified target: a single assignment to a field of a column went to `subscript_assign`, so an
    // existing column here is part of a multiple-column item, which is not executed yet.
    if target.live_columns().any(|c| c.name == col) {
        return Err(diag::unsupported_construct("field or subscript assignment in SET", pos));
    }
    let alias = target_alias(b, target_rt)?;
    let mut err = diag::column_of_relation_missing(&col, &target.name, pos);
    if col == alias {
        err = err.with_hint("SET target columns cannot be qualified with the relation name.");
    }
    Err(err)
}

/// Record that `col` is assigned by this statement; a second assignment is 42601.
pub(super) fn claim(seen: &mut Vec<i16>, col: &SetCol) -> Result<()> {
    if seen.contains(&col.attnum) {
        return Err(diag::multiple_assignments(&col.name, None));
    }
    seen.push(col.attnum);
    Ok(())
}

/// `DEFAULT` as the whole source expression. sqlparser yields an unquoted `default` identifier.
pub(super) fn is_default_keyword(e: &Expr) -> bool {
    matches!(e, Expr::Identifier(id) if id.quote_style.is_none() && id.value.eq_ignore_ascii_case("default"))
}

/// Generated and identity-ALWAYS columns accept only DEFAULT (PG `rewriteTargetListIU`; identity
/// is checked first, as in PG). These errors carry no position.
pub(super) fn check_default_only(col: &SetCol, is_default: bool) -> Result<()> {
    if is_default {
        return Ok(());
    }
    if col.identity_always {
        return Err(PgError::new(GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name))
            .with_detail(format!("Column \"{}\" is an identity column defined as GENERATED ALWAYS.", col.name)));
    }
    if col.generated {
        return Err(PgError::new(GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name))
            .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
    }
    Ok(())
}

/// Bind the value of a single-column assignment (`DEFAULT` or an assignment-coerced expression).
pub(super) fn bind_set_value(b: &mut Binder, value: &Expr, col: &SetCol) -> Result<BoundExpr> {
    if is_default_keyword(value) {
        return Ok(BoundExpr::new(ExprKind::SetToDefault { attnum: col.attnum }, col.ty));
    }
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    coerce_assignment(b, &arg, &col.name, col.ty)
}

/// Source of a multi-column assignment `SET (a, b) = <source>`: a parenthesized row, `ROW(..)`, or
/// a sub-SELECT (PG `transformMultiAssignRef`).
fn bind_multi_source(b: &mut Binder, a: &Assignment, cols: &[SetCol]) -> Result<BoundExpr> {
    let pos = b.pos(&a.value);
    if let Expr::Subquery(q) = &a.value {
        return bind_subquery_source(b, q, cols, &[], pos);
    }
    match row_source_items(b, a, cols.len())? {
        Some(items) => {
            let refs: Vec<&Expr> = items.iter().collect();
            bind_row_items(b, &refs, cols, pos)
        }
        None => Err(multi_source_error(pos)),
    }
}

/// The expressions of a row source, `t.*` items expanded; `None` for any other source.
pub(super) fn row_source_items(b: &mut Binder, a: &Assignment, targets: usize) -> Result<Option<Vec<Expr>>> {
    let items: Option<Vec<Expr>> = match &a.value {
        Expr::Tuple(items) => Some(items.clone()),
        Expr::Nested(e) if targets == 1 => Some(vec![e.as_ref().clone()]),
        Expr::Function(f) => row_function_args(f),
        _ => None,
    };
    items.map(|items| expand_row_stars(b, items)).transpose()
}

pub(super) fn multi_source_error(pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression"),
        pos,
    )
}

/// Each `t.*` item of a row source becomes the columns of `t` (PG `transformExpressionList`). A name that is
/// no FROM item stays a whole-row value.
fn expand_row_stars(b: &mut Binder, items: Vec<Expr>) -> Result<Vec<Expr>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Expr::QualifiedWildcard(name, _) = &item else {
            out.push(item);
            continue;
        };
        let qualifier = b.qual(name)?;
        if super::scope::find_rel_item(b, qualifier.schema_str(), &qualifier.name, qualifier.pos)?.is_none() {
            out.push(item);
            continue;
        }
        let written: Vec<Ident> = name.0.iter().filter_map(|part| part.as_ident().cloned()).collect();
        let span = written.first().map_or_else(sqlparser::tokenizer::Span::empty, |id| id.span);
        for (column, _) in super::scope::expand_star(b, Some(&qualifier), qualifier.pos)? {
            let mut path = written.clone();
            let mut field = Ident::with_quote('"', column);
            field.span = span;
            path.push(field);
            out.push(Expr::CompoundIdentifier(path));
        }
    }
    Ok(out)
}

/// `ROW(e1, e2, ..)` arguments when `f` is the unquoted function `row`.
fn row_function_args(f: &Function) -> Option<Vec<Expr>> {
    if !super::expr_func::is_row_keyword(f) {
        return None;
    }
    match &f.args {
        FunctionArguments::None => Some(Vec::new()),
        FunctionArguments::List(list) => {
            let mut out: Vec<Expr> = Vec::with_capacity(list.args.len());
            for arg in &list.args {
                match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(e.clone()),
                    FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                        out.push(Expr::QualifiedWildcard(name.clone(), AttachedToken::empty()))
                    }
                    _ => return None,
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// Row source: one expression per target column (`DEFAULT` allowed per item). A single target
/// yields its scalar value; several targets yield a `Row` of coerced values.
fn bind_row_items(b: &mut Binder, items: &[&Expr], cols: &[SetCol], pos: Option<u32>) -> Result<BoundExpr> {
    if items.len() != cols.len() {
        return Err(diag::syntax("number of columns does not match number of values", pos));
    }
    let mut args: Vec<BoundExpr> = Vec::with_capacity(cols.len());
    for (&e, col) in items.iter().zip(cols.iter()) {
        let is_default = is_default_keyword(e);
        let v = bind_set_value(b, e, col)?;
        check_default_only(col, is_default)?;
        args.push(v);
    }
    if args.len() == 1 {
        if let Some(v) = args.pop() {
            return Ok(v);
        }
    }
    let names: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
    Ok(BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), TypeId::of(oids::RECORD)))
}

/// Sub-SELECT source: `SubLink{kind: Row}`. An output that is not of its column's type is
/// assignment-coerced in the projection of a plain sub-SELECT. Under DISTINCT, ORDER BY or a set
/// operation the coercion would change the rows chosen, which is 0A000.
/// `parts` says, by output, which values go into a part of their column, for the wording of a mismatch.
pub(super) fn bind_subquery_source(
    b: &mut Binder,
    q: &Query,
    cols: &[SetCol],
    parts: &[Option<&Indirect>],
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let mut bq = bind_nested_query(b, q, ExprCtx::update_set())?;
    if bq.output.len() != cols.len() {
        return Err(diag::syntax("number of columns does not match number of values", pos));
    }
    for (n, col) in cols.iter().enumerate() {
        check_default_only(col, false)?;
        let Some(ty) = bq.output.get(n).map(|out| out.ty) else { continue };
        if ty.oid == col.ty.oid && (col.ty.typmod == -1 || ty.typmod == col.ty.typmod) {
            continue;
        }
        // The sub-select's column is a record by the time it is assigned, however it is written.
        if let Some(output) = bq.output.get(n) {
            let value = BoundArg { expr: BoundExpr::null(output.ty), pos };
            if let Some(error) = record_to_composite_error(b, &value, col.ty) {
                return Err(error);
            }
        }
        let unsupported = || diag::unsupported_construct("type coercion of a multiple-column UPDATE sub-SELECT", pos);
        let plain = bq.order_by.is_empty();
        let QueryBody::Select(select) = &mut bq.body else { return Err(unsupported()) };
        if !plain || !matches!(select.distinct, DistinctSpec::None) {
            return Err(unsupported());
        }
        let target = select.target_list.iter_mut().filter(|t| !t.junk).nth(n).ok_or_else(unsupported)?;
        let arg = BoundArg { expr: target.expr.clone(), pos };
        let coerced = match parts.get(n).copied().flatten() {
            Some(part) => insert_target::coerce_indirect(b, &arg, &col.name, col.ty, part)?,
            None => coerce_assignment(b, &arg, &col.name, col.ty)?,
        };
        target.expr = coerced;
        if let Some(out) = bq.output.get_mut(n) {
            out.ty = col.ty;
        }
    }
    b.scope_mut()?.has_sublinks = true;
    Ok(BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Row,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(bq),
        })),
        TypeId::of(oids::RECORD),
    ))
}

/// Mark `attnum` of the DML target as updated (ACL `update_cols`).
fn mark_update(b: &mut Binder, target_rt: u32, attnum: i16) -> Result<()> {
    let entry = dml_target_entry_mut(b, target_rt)?;
    mark_access(&mut entry.access, AccessKind::Update, attnum);
    Ok(())
}

fn dml_target_entry_mut<'b>(b: &'b mut Binder<'_>, target_rt: u32) -> Result<&'b mut RangeEntry> {
    let idx = (target_rt as usize).wrapping_sub(1);
    b.scope_mut()?
        .range_table
        .get_mut(idx)
        .ok_or_else(|| PgError::internal("binder: DML target range entry missing"))
}

fn target_alias(b: &Binder, target_rt: u32) -> Result<String> {
    let idx = (target_rt as usize).wrapping_sub(1);
    Ok(b.scope()?.range_table.get(idx).map(|e| e.alias.clone()).unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// Syntax helpers
// ---------------------------------------------------------------------------------------------

/// 42601 `syntax error at or near "tok"` for constructs PGArbor rejects (MySQL/SQLite/MSSQL extras).
/// PG's error for a clause keyword the grammar does not take here. The clause has no span of its own, so
/// its position is the first top-level occurrence of the keyword after the statement start `from`.
fn clause_error(b: &Binder, from: Option<u32>, word: &str) -> PgError {
    match top_level_keyword(b, from, word) {
        Some((pos, text)) => diag::syntax_error_near(&text, Some(pos)),
        None => syntax_at(word),
    }
}

/// The first bare `word` (case-insensitive) outside parentheses, quotes and comments, from char position
/// `from` (or the text start) up to the statement's `;`: its position and source spelling.
fn top_level_keyword(b: &Binder, from: Option<u32>, word: &str) -> Option<(u32, String)> {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::{Token, Tokenizer};

    let tokens = Tokenizer::new(&PostgreSqlDialect {}, b.src.text()).tokenize_with_location().ok()?;
    let mut tokens = tokens.into_iter().filter(|t| !matches!(t.token, Token::Whitespace(_))).peekable();
    let mut depth = 0usize;
    let mut after_period = false;
    while let Some(token) = tokens.next() {
        let Some(pos) = b.src.pos_of_span(token.span) else { continue };
        if from.is_some_and(|start| pos < start) {
            continue;
        }
        let qualified = after_period;
        after_period = matches!(token.token, Token::Period);
        match token.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::SemiColon if depth == 0 => return None,
            Token::Word(w) if depth == 0 && !qualified && w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word) => {
                if !word.eq_ignore_ascii_case("ORDER") || tokens.peek().is_some_and(|t| {
                    matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("BY"))
                }) {
                    return Some((pos, w.value));
                }
            }
            _ => {}
        }
    }
    None
}

fn syntax_at(token: &str) -> PgError {
    diag::syntax_error_near(token, None)
}

/// The plain `name [AS alias]` target of UPDATE / DELETE; table functions, derived tables and
/// other factors are 42601.
pub(super) fn plain_table_target(tf: &TableFactor) -> Result<(&ObjectName, Option<&Ident>)> {
    match tf {
        TableFactor::Table { name, alias, args: None, .. } => Ok((name, alias.as_ref().map(|a| &a.name))),
        _ => Err(syntax_at("(")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_col(attnum: i16, name: &str, generated: bool, identity_always: bool) -> SetCol {
        SetCol { attnum, name: name.to_string(), ty: TypeId::of(oids::INT4), generated, identity_always }
    }

    #[test]
    fn default_keyword_is_unquoted_default_identifier_only() {
        assert!(is_default_keyword(&Expr::Identifier(Ident::new("DEFAULT"))));
        assert!(is_default_keyword(&Expr::Identifier(Ident::new("default"))));
        let mut quoted = Ident::new("default");
        quoted.quote_style = Some('"');
        assert!(!is_default_keyword(&Expr::Identifier(quoted)));
        assert!(!is_default_keyword(&Expr::Identifier(Ident::new("defaults"))));
    }

    #[test]
    fn duplicate_assignment_is_42601_without_position() {
        let mut seen: Vec<i16> = Vec::new();
        assert!(claim(&mut seen, &set_col(1, "a", false, false)).is_ok());
        let err = claim(&mut seen, &set_col(1, "a", false, false)).err().expect("duplicate must fail");
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(err.message, "multiple assignments to same column \"a\"");
        assert_eq!(err.position, None);
        assert!(claim(&mut seen, &set_col(2, "b", false, false)).is_ok());
    }

    #[test]
    fn generated_column_accepts_only_default() {
        let g = set_col(2, "g", true, false);
        assert!(check_default_only(&g, true).is_ok());
        let err = check_default_only(&g, false).err().expect("non-default must fail");
        assert_eq!(err.sqlstate.code(), "428C9");
        assert_eq!(err.message, "column \"g\" can only be updated to DEFAULT");
        assert_eq!(err.detail.as_deref(), Some("Column \"g\" is a generated column."));
    }

    #[test]
    fn identity_always_column_accepts_only_default() {
        let id = set_col(1, "id", false, true);
        assert!(check_default_only(&id, true).is_ok());
        let err = check_default_only(&id, false).err().expect("non-default must fail");
        assert_eq!(err.sqlstate.code(), "428C9");
        assert_eq!(err.message, "column \"id\" can only be updated to DEFAULT");
        assert_eq!(
            err.detail.as_deref(),
            Some("Column \"id\" is an identity column defined as GENERATED ALWAYS.")
        );
    }

    #[test]
    fn plain_column_accepts_any_value() {
        let a = set_col(1, "a", false, false);
        assert!(check_default_only(&a, false).is_ok());
    }

    #[test]
    fn update_and_delete_register_target_once() {
        use crate::binder::context::{BindContext, BindSession};
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::testing;
        use pgarbor_types::context::IoConfig;

        let (mut kv, env) = testing::bootstrapped().unwrap();
        let spec = CreateTableSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "t".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::of(oids::INT4)), ColumnSpec::new("b", TypeId::of(oids::TEXT))],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_r, env2) = testing::run(&mut kv, &env, |t| {
            t.create_table(&spec)?;
            Ok(())
        })
        .unwrap();
        let ctx = BindContext {
            env: &env2,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        for sql in ["UPDATE t SET b = b || '!' WHERE a = 1", "DELETE FROM t WHERE a = 2", "UPDATE t x SET b = 'q' WHERE x.a = 1"] {
            let raw = crate::parser::parse_one(sql).unwrap();
            crate::binder::bind(&raw, &ctx).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
}
