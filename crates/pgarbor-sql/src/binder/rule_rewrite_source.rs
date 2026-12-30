//! Affected-row source subquery construction, view barrier pushdown, and generated-column expansion.
use pgarbor_catalog::model::{RelKind, Relation};
use pgarbor_common::{PgError, Result};

use super::attach_mod::deepen;
use super::super::context::Binder;
use super::super::rule_walk::{walk_expr, walk_stmt};
use super::super::{ddl_view, scope, view_dml};
use super::{ctes_of, feature, limit_exceeded, unsupported, NEW_MARK, OLD_MARK};
use crate::ir::{
    AccessNeeded, Assignment, BoolExpr, BoolOp, BoundExpr, BoundInsert, BoundQuery, BoundSelect, BoundStatement,
    BoundValues, ExprKind, FromItem, InsertSource, OutputColumn, QueryBody, RangeColumn, RangeEntry, RangeKind,
    RowExpr, TargetEntry, TargetTable,
};

/// What an UPDATE or DELETE gives to an action that reads neither OLD nor NEW, when its own condition does not
/// read the target either: PG `rewriteRuleAction` then leaves the target out, so the action runs once, or once
/// per row of the other relations, however many rows the target has.
pub(super) struct Unread {
    /// The rows of the other relations, along with the WITH list; `None` without either.
    pub(super) source: Option<Source>,
    /// The condition of the statement, when there is no source to apply it.
    pub(super) where_: Option<BoundExpr>,
}

/// The affected rows of the statement being rewritten.
#[derive(Clone)]
pub(super) struct Source {
    pub(super) entry: RangeEntry,
    /// Attribute slots of the target; NEW column `a` is source column `width + a`.
    pub(super) width: i16,
    /// Which attribute slots are dropped columns, which a whole-row reference leaves out.
    pub(super) dropped: Vec<bool>,
    /// Columns an UPDATE sets together from one sub-SELECT: a rule cannot read their NEW values.
    pub(super) set_together: Vec<i16>,
    /// The target in the source's own range table; `None` for an INSERT, whose rows have no version yet.
    pub(super) target_rt: Option<u32>,
    /// System columns that rules read, in the order they follow the OLD and NEW columns.
    pub(super) system: Vec<i16>,
}

/// The new value of column `attnum` as one expression of its own (PG `ReplaceVarFromTargetList`, which
/// refuses a column whose value reads the output of a multiple assignment's sub-select).
pub(super) fn assigned_value(a: &Assignment, attnum: i16) -> Option<&BoundExpr> {
    let value = match &a.value.kind {
        _ if a.targets.len() == 1 => Some(&a.value),
        ExprKind::Row(row) => a.targets.iter().position(|t| t.attnum == attnum).and_then(|i| row.args.get(i)),
        _ => None,
    };
    value.filter(|v| !reads_row_source(v))
}

/// Whether `value` stores output of a `(..) = (SELECT ..)` item, as a whole or into a part of the column.
/// A comparison of a row with a sub-select reads its sub-select's fields too, but stores none of them.
fn reads_row_source(value: &BoundExpr) -> bool {
    match &value.kind {
        ExprKind::SubLink(link) => link.kind == crate::ir::SubLinkKind::Row,
        ExprKind::FieldSelect(select) => reads_row_source(&select.arg),
        ExprKind::SubscriptAssign(s) => reads_row_source(&s.value) || reads_row_source(&s.container),
        ExprKind::FieldAssign(f) => reads_row_source(&f.value) || reads_row_source(&f.container),
        ExprKind::Row(row) => row.args.iter().any(reads_row_source),
        _ => false,
    }
}

pub(super) fn set_together_error() -> PgError {
    feature(
        "NEW variables in ON UPDATE rules cannot reference columns that are part of a multiple assignment in the \
         subject UPDATE command",
    )
}

/// The system columns of OLD and NEW that the placeholders below `e` read.
pub(super) fn note_system(e: &BoundExpr, found: &mut Vec<i16>) {
    if let ExprKind::Column(c) = &e.kind
        && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK) && c.attnum < 0 && !found.contains(&c.attnum) {
            found.push(c.attnum);
        }
}

impl Source {
    /// Make the rows carry the system columns `attnums` too. As in PostgreSQL those of NEW are the ones
    /// of the row an UPDATE replaces, and NULL for a row that an INSERT is about to add.
    pub(super) fn carry_system(&mut self, attnums: &[i16]) -> Result<()> {
        for &attnum in attnums {
            if self.system.contains(&attnum) {
                continue;
            }
            let RangeKind::Subquery { query } = &mut self.entry.kind else {
                return Err(PgError::internal("rule rows are not a query"));
            };
            let QueryBody::Select(sel) = &mut query.body else {
                return Err(PgError::internal("rule rows are not a SELECT"));
            };
            let ty = scope::system_type(attnum);
            let expr = match self.target_rt {
                Some(rt) => BoundExpr::column(0, rt, attnum, ty),
                None => BoundExpr::null(ty),
            };
            let name = scope::system_name(attnum).unwrap_or_default().to_string();
            sel.target_list.push(output(expr, name.clone()));
            query.output.push(OutputColumn { name: name.clone(), ty, origin: None });
            self.entry.columns.push(RangeColumn { name, ty, dropped: false, mark: Default::default() });
            self.system.push(attnum);
        }
        Ok(())
    }

    /// The source column that holds the system column `attnum`.
    pub(super) fn system_column(&self, attnum: i16) -> Result<i16> {
        let before = self.system.iter().position(|a| *a == attnum);
        before
            .and_then(|i| i16::try_from(i).ok())
            .and_then(|i| self.width.checked_mul(2)?.checked_add(i)?.checked_add(1))
            .ok_or_else(|| PgError::internal("system column missing from the rule rows"))
    }

    /// Point every placeholder below `stmt` at range entry `rt` of the level `home` levels deep.
    pub(super) fn resolve(&self, stmt: &mut BoundStatement, rt: u32, home: u32) -> Result<()> {
        walk_stmt(stmt, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind
                && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK) {
                    if depth < home {
                        return Err(unsupported("OLD or NEW in this part of a rule action"));
                    }
                    if c.attnum < 0 {
                        c.attnum = self.system_column(c.attnum)?;
                        c.rt_index = rt;
                        c.levels_up = depth - home;
                        return Ok(false);
                    }
                    if c.attnum == 0 {
                        let new = c.rt_index == NEW_MARK;
                        e.kind = ExprKind::Row(Box::new(self.whole_row(new, rt, depth - home)?));
                        return Ok(true);
                    }
                    if c.rt_index == NEW_MARK {
                        if self.set_together.contains(&c.attnum) {
                            return Err(set_together_error());
                        }
                        c.attnum += self.width;
                    }
                    c.rt_index = rt;
                    c.levels_up = depth - home;
                }
            Ok(false)
        })
    }

    /// The OLD or NEW row as a `ROW(..)` of the source's columns.
    pub(super) fn whole_row(&self, new: bool, rt: u32, levels_up: u32) -> Result<RowExpr> {
        if new && !self.set_together.is_empty() {
            return Err(set_together_error());
        }
        let skip = if new { self.width } else { 0 };
        let mut row = RowExpr { args: Vec::new(), names: Vec::new(), explicit_cast: false, join_alias: None, version: None };
        for (i, _) in (1..=self.width).zip(&self.dropped).filter(|(_, dropped)| !**dropped) {
            let attnum = skip + i;
            let column = usize::try_from(attnum - 1)
                .ok()
                .and_then(|at| self.entry.columns.get(at))
                .ok_or_else(|| PgError::internal("rule row column out of range"))?;
            row.args.push(BoundExpr::column(levels_up, rt, attnum, column.ty));
            row.names.push(column.name.split_once('.').map_or(column.name.as_str(), |(_, n)| n).to_string());
        }
        Ok(row)
    }

    /// See [`Unread`].
    pub(super) fn without_target(&self, stmt: &BoundStatement) -> Result<Option<Unread>> {
        let (target_rt, where_, others) = match stmt {
            BoundStatement::Update(u) => (u.target_rt, &u.where_, u.from.len()),
            BoundStatement::Delete(d) => (d.target_rt, &d.where_, d.using.len()),
            _ => return Ok(None),
        };
        let mut reads_target = false;
        if let Some(w) = where_ {
            walk_expr(&mut w.clone(), 0, &mut |e, depth| {
                reads_target |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == target_rt);
                Ok(reads_target)
            })?;
        }
        if reads_target {
            return Ok(None);
        }
        if others == 0 && ctes_of(stmt).is_empty() {
            return Ok(Some(Unread { source: None, where_: where_.clone() }));
        }
        let mut source = self.clone();
        let RangeKind::Subquery { query } = &mut source.entry.kind else {
            return Err(PgError::internal("rule rows are not a query"));
        };
        let QueryBody::Select(sel) = &mut query.body else {
            return Err(PgError::internal("rule rows are not a SELECT"));
        };
        sel.from.remove(0);
        sel.where_ = where_.clone();
        for target in &mut sel.target_list {
            target.expr = BoundExpr::null(target.expr.ty);
        }
        Ok(Some(Unread { source: Some(source), where_: None }))
    }

    pub(super) fn of(b: &mut Binder, stmt: &BoundStatement, rel: &Relation) -> Result<Source> {
        let width = i16::try_from(rel.columns.len()).map_err(|_| limit_exceeded("too many columns"))?;
        let nulls = |prefix: &str| -> Vec<TargetEntry> {
            rel.columns.iter().map(|c| output(BoundExpr::null(c.type_id), format!("{prefix}.{}", c.name))).collect()
        };
        let mut sel = BoundSelect::empty();
        let mut set_together = Vec::new();
        let target_rt = match stmt {
            BoundStatement::Update(upd) => Some(upd.target_rt),
            BoundStatement::Delete(del) => Some(del.target_rt),
            _ => None,
        };
        match stmt {
            BoundStatement::Insert(ins) => {
                sel.target_list = nulls("old");
                insert_rows(ins, &mut sel)?;
            }
            BoundStatement::Update(upd) => {
                let (range_table, remaining) = dml_range_table(b, &upd.range_table, upd.target_rt, rel, &upd.policies)?;
                sel.range_table = range_table;
                sel.from = std::iter::once(FromItem::Range(upd.target_rt)).chain(upd.from.clone()).collect();
                sel.where_ = with_policies(rel, &remaining, &upd.where_);
                sel.target_list = old_columns(rel, upd.target_rt);
                let first_new = sel.target_list.len();
                for c in &rel.columns {
                    let assigned = upd
                        .assignments
                        .iter()
                        .find(|a| a.targets.iter().any(|t| t.attnum == c.attnum));
                    let expr = match assigned {
                        Some(a) => match assigned_value(a, c.attnum) {
                            Some(v) if matches!(v.kind, ExprKind::SetToDefault { .. }) => {
                                column_default(&upd.target, c.attnum, c.type_id)
                            }
                            Some(v) => v.clone(),
                            None => {
                                set_together.push(c.attnum);
                                BoundExpr::null(c.type_id)
                            }
                        },
                        None if c.dropped => BoundExpr::null(c.type_id),
                        None => BoundExpr::column(0, upd.target_rt, c.attnum, c.type_id),
                    };
                    sel.target_list.push(output(expr, format!("new.{}", c.name)));
                }
                if let Some(new) = sel.target_list.get_mut(first_new..) {
                    expand_generated(&upd.target, new)?;
                }
            }
            BoundStatement::Delete(del) => {
                let (range_table, remaining) = dml_range_table(b, &del.range_table, del.target_rt, rel, &del.policies)?;
                sel.range_table = range_table;
                sel.from = std::iter::once(FromItem::Range(del.target_rt)).chain(del.using.clone()).collect();
                sel.where_ = with_policies(rel, &remaining, &del.where_);
                sel.target_list = old_columns(rel, del.target_rt);
                sel.target_list.extend(nulls("new"));
            }
            _ => return Err(PgError::internal("rule source of a non-DML statement")),
        }
        sel.has_sublinks = true;
        let output: Vec<OutputColumn> = sel
            .target_list
            .iter()
            .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: None })
            .collect();
        let columns = output.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() }).collect();
        // The statement's WITH list goes with the rows it produces: references from `sel` keep their
        // level, and the action that reads the rows runs each CTE once.
        let mut rows = query_of(QueryBody::Select(Box::new(sel)), output);
        rows.ctes = ctes_of(stmt).to_vec();
        let entry = RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(rows) },
            alias: crate::ir::RULE_ROWS_ALIAS.to_string(),
            columns,
            lateral: false,
            visible: false,
            written_alias: false,
            access: AccessNeeded::default(),
        };
        let dropped = rel.columns.iter().map(|c| c.dropped).collect();
        Ok(Source { entry, width, dropped, set_together, target_rt, system: Vec::new() })
    }
}

pub(in super::super) fn query_of(body: QueryBody, output: Vec<OutputColumn>) -> BoundQuery {
    BoundQuery {
        ctes: Vec::new(),
        body,
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    }
}

pub(super) fn output(expr: BoundExpr, name: String) -> TargetEntry {
    TargetEntry { expr, name, junk: false, origin: None }
}

fn old_columns(rel: &Relation, rt: u32) -> Vec<TargetEntry> {
    rel.columns
        .iter()
        .map(|c| {
            let expr = if c.dropped {
                BoundExpr::null(c.type_id)
            } else {
                BoundExpr::column(0, rt, c.attnum, c.type_id)
            };
            output(expr, format!("old.{}", c.name))
        })
        .collect()
}

/// The range table of an UPDATE / DELETE as a query reads it: a view target is expanded.
/// When a `security_barrier` view with rules sits under another `security_barrier` view, PG 18.7
/// keeps the outer barrier quals on the inner view's subquery scan (bug #17972).
fn dml_range_table(
    b: &mut Binder,
    rt: &[RangeEntry],
    target_rt: u32,
    rel: &Relation,
    policies: &[BoundExpr],
) -> Result<(Vec<RangeEntry>, Vec<BoundExpr>)> {
    let mut range_table = rt.to_vec();
    let entry = (target_rt as usize)
        .checked_sub(1)
        .and_then(|i| range_table.get_mut(i))
        .ok_or_else(|| PgError::internal("DML target range entry missing"))?;
    // `privileges_of` covers what the statement needs on its target; the rows read for the rules need nothing.
    entry.access = AccessNeeded { check_as: entry.access.check_as, ..AccessNeeded::default() };
    let mut remaining = policies.to_vec();
    if rel.kind == RelKind::View {
        let mut query = view_dml::bind_view_query(b, rel)?;
        if ddl_view::is_security_barrier(rel) && !policies.is_empty() {
            entry.access.view = Some(rel.oid);
            remaining = push_policies_into_view(&mut query, target_rt, &remaining)?;
        }
        entry.kind = RangeKind::Subquery { query: Box::new(query) };
    }
    Ok((range_table, remaining))
}

/// Push outer `security_barrier` policies into a bare single-SELECT ruled `security_barrier` view
/// when safe (no WHERE/GROUP BY/HAVING/DISTINCT/LIMIT/OFFSET/windows/aggs/SRFs and column refs map
/// directly to non-sublink target entries). Unpushed policies stay in the returned `Vec`.
pub(super) fn push_policies_into_view(query: &mut BoundQuery, target_rt: u32, policies: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
    let can_push = query.ctes.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && !query.limit_all
        && query.locking.is_empty();
    let QueryBody::Select(sel) = &mut query.body else { return Ok(policies.to_vec()) };
    let bare = can_push
        && sel.where_.is_none()
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, crate::ir::DistinctSpec::None)
        && sel.windows.is_empty()
        && !sel.has_aggs
        && !sel.has_windows
        && !sel.has_target_srfs;
    if !bare {
        return Ok(policies.to_vec());
    }
    let visible: Vec<BoundExpr> = sel.target_list.iter().filter(|t| !t.junk).map(|t| t.expr.clone()).collect();
    let mut remaining = Vec::new();
    for policy in policies {
        let mut mapped = policy.clone();
        let mut ok = true;
        walk_expr(&mut mapped, 0, &mut |e, depth| {
            let ExprKind::Column(c) = &e.kind else { return Ok(false) };
            if c.levels_up != depth {
                return Ok(false);
            }
            if c.rt_index != target_rt || c.attnum < 1 {
                ok = false;
                return Ok(true);
            }
            let Some(expr) = usize::try_from(c.attnum - 1).ok().and_then(|i| visible.get(i)) else {
                ok = false;
                return Ok(true);
            };
            if expr.contains_sublink() {
                ok = false;
                return Ok(true);
            }
            *e = scope::shift_levels(expr.clone(), depth)?;
            Ok(true)
        })?;
        if ok {
            sel.has_sublinks |= mapped.contains_sublink();
            sel.where_ = Some(conjoin(sel.where_.take(), mapped));
        } else {
            remaining.push(policy.clone());
        }
    }
    Ok(remaining)
}

pub(super) fn column_default(target: &TargetTable, attnum: i16, ty: pgarbor_types::TypeId) -> BoundExpr {
    target.column(attnum).and_then(|c| c.default.clone()).unwrap_or_else(|| BoundExpr::null(ty))
}

/// The NEW value of a stored generated column that the rule's UPDATE does not set: its generation
/// expression over the NEW values of the other columns (PG adds generated columns to the target list
/// before rules are fired, so a rule condition reads the recomputed value). `None` for other columns.
pub(super) fn new_generated(
    target: &TargetTable,
    attnum: i16,
    target_rt: u32,
    assignments: &[Assignment],
    depth: u32,
) -> Result<Option<BoundExpr>> {
    let Some((_, generation)) = target.column(attnum).and_then(|c| c.generated.as_ref()) else { return Ok(None) };
    let expr = generation.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let ExprKind::Column(c) = &x.kind else { return Ok(x) };
        if c.levels_up != 0 || c.rt_index != 1 {
            return Ok(x);
        }
        if c.attnum == -6 {
            return Ok(BoundExpr::constant(pgarbor_types::Datum::Oid(target.oid), x.ty));
        }
        let assigned = assignments.iter().find(|a| a.targets.iter().any(|t| t.attnum == c.attnum));
        match assigned {
            Some(a) => deepen(assigned_value(a, c.attnum).ok_or_else(set_together_error)?.clone(), depth),
            None => Ok(BoundExpr::column(depth, target_rt, c.attnum, x.ty)),
        }
    })?;
    Ok(Some(expr))
}

/// Fill in the NEW values of generated columns: each is its generation expression over the other NEW
/// values. `new` is the tail of a target list, one entry for each column of `target`, in order.
fn expand_generated(target: &TargetTable, new: &mut [TargetEntry]) -> Result<()> {
    let values: Vec<(i16, BoundExpr)> =
        target.columns.iter().zip(new.iter()).map(|(c, e)| (c.attnum, e.expr.clone())).collect();
    for (column, entry) in target.columns.iter().zip(new.iter_mut()) {
        let Some((_, generation)) = &column.generated else { continue };
        entry.expr = generation.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            let ExprKind::Column(c) = &x.kind else { return Ok(x) };
            if c.levels_up != 0 || c.rt_index != 1 {
                return Ok(x);
            }
            if c.attnum == -6 {
                return Ok(BoundExpr::constant(pgarbor_types::Datum::Oid(target.oid), x.ty));
            }
            Ok(values.iter().find(|(a, _)| *a == c.attnum).map(|(_, v)| v.clone()).unwrap_or(x))
        })?;
    }
    Ok(())
}

/// Make `sel` produce the NEW columns of the rows an INSERT proposes, after the columns it already has.
fn insert_rows(ins: &BoundInsert, sel: &mut BoundSelect) -> Result<()> {
    let target = &ins.target;
    let position = |attnum: i16| ins.columns.iter().position(|a| *a == attnum);
    // One VALUES row is read in place; several rows and queries become a derived table.
    let inner: Option<BoundQuery> = match &ins.source {
        InsertSource::DefaultValues => None,
        InsertSource::Values(rows) if rows.len() == 1 => None,
        InsertSource::Values(rows) => {
            let types: Vec<pgarbor_types::TypeId> = ins
                .columns
                .iter()
                .map(|a| target.column(*a).map(|c| c.ty).ok_or_else(|| PgError::internal("INSERT column out of range")))
                .collect::<Result<_>>()?;
            let rows: Vec<Vec<BoundExpr>> = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .zip(&ins.columns)
                        .zip(&types)
                        .map(|((e, a), ty)| match e.kind {
                            ExprKind::SetToDefault { .. } => column_default(target, *a, *ty),
                            _ => e.clone(),
                        })
                        .collect()
                })
                .collect();
            let output = types.iter().map(|t| OutputColumn { name: "column".into(), ty: *t, origin: None }).collect();
            Some(query_of(QueryBody::Values(BoundValues { types, rows }), output))
        }
        InsertSource::Query(q) => Some((**q).clone()),
    };
    if let Some(query) = inner {
        let columns = query
            .output
            .iter()
            .map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() })
            .collect();
        sel.range_table.push(RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(query) },
            alias: "*rule_values*".to_string(),
            columns,
            lateral: false,
            visible: false,
            written_alias: false,
            access: AccessNeeded::default(),
        });
        sel.from.push(FromItem::Range(1));
    }
    let derived = !sel.from.is_empty();
    let first_new = sel.target_list.len();
    for c in &target.columns {
        let expr = match position(c.attnum) {
            Some(i) if derived => {
                let n = i16::try_from(i + 1).map_err(|_| limit_exceeded("too many columns"))?;
                BoundExpr::column(0, 1, n, c.ty)
            }
            Some(i) => match &ins.source {
                InsertSource::Values(rows) => match rows.first().and_then(|r| r.get(i)) {
                    Some(e) if !matches!(e.kind, ExprKind::SetToDefault { .. }) => e.clone(),
                    _ => column_default(target, c.attnum, c.ty),
                },
                _ => return Err(PgError::internal("INSERT source without columns")),
            },
            None if c.dropped || c.generated.is_some() => BoundExpr::null(c.ty),
            None => column_default(target, c.attnum, c.ty),
        };
        sel.target_list.push(output(expr, format!("new.{}", c.name)));
    }
    if let Some(new) = sel.target_list.get_mut(first_new..) {
        expand_generated(target, new)?;
    }
    Ok(())
}

/// The condition of the rows a rewritten UPDATE or DELETE of `rel` changes: `where_` behind the row security
/// conditions. Where `rel` is a non-`security_barrier` view, those are of `security_barrier` views over it,
/// and PostgreSQL 18.7 loses them; a `security_barrier` view keeps them (bug #17972).
pub(super) fn with_policies(rel: &Relation, policies: &[BoundExpr], where_: &Option<BoundExpr>) -> Option<BoundExpr> {
    let policies = if rel.kind == RelKind::View && !ddl_view::is_security_barrier(rel) { &[] } else { policies };
    policies.iter().chain(where_).cloned().fold(None, |all, q| Some(conjoin(all, q)))
}

pub(super) fn conjoin(where_: Option<BoundExpr>, extra: BoundExpr) -> BoundExpr {
    match where_ {
        None => extra,
        Some(w) => BoundExpr {
            ty: pgarbor_types::TypeId::BOOL,
            kind: ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: vec![w, extra] })),
            collation: 0,
        },
    }
}
