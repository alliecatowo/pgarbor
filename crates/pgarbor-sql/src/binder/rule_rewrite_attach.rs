//! Attaching rule-rewritten actions to affected rows, flattening single-table updates, and restricting
//! the original statement by conditional INSTEAD rules.
use pgarbor_catalog::model::IdentityKind;
use pgarbor_common::{Oid, PgError, Result};

use super::super::rule_walk::walk_expr;
use super::source_mod::{assigned_value, column_default, conjoin, new_generated, output, query_of, set_together_error, Source};
use super::{limit_exceeded, unsupported, ACTION_VALUES, NEW_MARK, OLD_MARK};
use crate::ir::{
    AccessNeeded, BoolTestKind, BooleanTest, BoundExpr, BoundInsert, BoundQuery, BoundSelect, BoundStatement,
    BoundValues, ExprKind, FromItem, InsertSource, OutputColumn, Overriding, QueryBody, RangeColumn, RangeEntry,
    RangeKind,
};

/// Flatten a plain single-table `DELETE -> UPDATE` rule's `*rule_rows*` subquery directly into `u`
/// at range-table index `1`, shifting `u`'s existing range entries by `+1`. This matches PG 18.7's
/// `rewriteHandler.c` range-table order (`base_tbl` before `base_tbl_1` in `updatable_views:3187`,
/// `foo_1` before `foo_2` in `returning:682`) without affecting view/join sources (`returning:710`).
pub(super) fn try_flatten_update_source(
    u: &mut crate::ir::BoundUpdate,
    source: &Source,
    qual0: Option<&BoundExpr>,
    qual1: Option<&BoundExpr>,
) -> Result<bool> {
    if !source_reads_same_target(source, u.target.oid) {
        return Ok(false);
    }
    let RangeKind::Subquery { query } = &source.entry.kind else { return Ok(false) };
    if !query.ctes.is_empty()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
        || query.limit_all
        || !query.locking.is_empty()
    {
        return Ok(false);
    }
    let QueryBody::Select(sel) = &query.body else { return Ok(false) };
    let plain = sel.range_table.len() == 1
        && sel.from.len() == 1
        && matches!(sel.from.first(), Some(FromItem::Range(1)))
        && sel.having.is_none()
        && sel.group_by.exprs.is_empty()
        && sel.group_by.sets.is_none()
        && matches!(sel.distinct, crate::ir::DistinctSpec::None)
        && sel.windows.is_empty()
        && !sel.has_aggs
        && !sel.has_windows
        && !sel.has_target_srfs
        && sel.where_.as_ref().is_none_or(|w| !w.contains_sublink());
    if !plain {
        return Ok(false);
    }
    // Only flatten when every `OLD_MARK`/`NEW_MARK` maps cleanly to a column or NULL (i.e. DELETE).
    let mut can_map = true;
    let mut probe = u.clone();
    super::super::rule_walk::walk_update(&mut probe, 0, &mut |e, _depth| {
        if let ExprKind::Column(c) = &e.kind
            && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK)
        {
            let target_list = if c.rt_index == NEW_MARK {
                usize::try_from(source.width).ok().and_then(|w| {
                    usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| sel.target_list.get(w + i))
                })
            } else if c.attnum > 0 {
                usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| sel.target_list.get(i))
            } else {
                None
            };
            let ok = if c.attnum < 0 && c.rt_index == OLD_MARK {
                true
            } else if c.attnum == 0 {
                false
            } else if let Some(tle) = target_list {
                matches!(&tle.expr.kind, ExprKind::Const(pgarbor_types::Datum::Null))
                    || matches!(&tle.expr.kind, ExprKind::Column(tc) if tc.levels_up == 0 && tc.rt_index == 1)
            } else {
                false
            };
            if !ok {
                can_map = false;
                return Ok(true);
            }
        }
        Ok(false)
    })?;
    if !can_map {
        return Ok(false);
    }
    let old_entry = sel.range_table[0].clone();
    let old_where = sel.where_.clone();
    let old_targets = sel.target_list.clone();
    let width = source.width;
    shift_update_rt(u)?;
    u.range_table.insert(0, old_entry);
    u.from.push(FromItem::Range(1));
    if let Some(w) = old_where {
        u.where_ = Some(conjoin(u.where_.take(), w));
    }
    for q in [qual0, qual1].into_iter().flatten() {
        u.where_ = Some(conjoin(u.where_.take(), q.clone()));
    }
    super::super::rule_walk::walk_update(u, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind
            && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK)
        {
            if c.attnum < 0 && c.rt_index == OLD_MARK {
                c.rt_index = 1;
                c.levels_up = depth;
                return Ok(false);
            }
            let idx = if c.rt_index == NEW_MARK {
                usize::try_from(width).ok().and_then(|w| usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1)).map(|i| w + i))
            } else {
                usize::try_from(c.attnum).ok().and_then(|a| a.checked_sub(1))
            };
            if let Some(tle) = idx.and_then(|i| old_targets.get(i)) {
                match &tle.expr.kind {
                    ExprKind::Const(pgarbor_types::Datum::Null) => {
                        *e = BoundExpr::null(e.ty);
                        return Ok(true);
                    }
                    ExprKind::Column(tc) if tc.levels_up == 0 && tc.rt_index == 1 => {
                        c.rt_index = 1;
                        c.attnum = tc.attnum;
                        c.levels_up = depth;
                        return Ok(false);
                    }
                    _ => {}
                }
            }
        }
        Ok(false)
    })?;
    Ok(true)
}

/// Whether `source` (`*rule_rows*`) reads directly from the same base table as an action's target
/// (e.g. `DELETE FROM base_tbl` rewritten by a rule into `UPDATE base_tbl`, matching PG 18.7's alias
/// order where the original scan precedes the action target). Returns `false` for views/subqueries.
pub(super) fn source_reads_same_target(source: &Source, target_oid: Oid) -> bool {
    let RangeKind::Subquery { query } = &source.entry.kind else { return false };
    let QueryBody::Select(sel) = &query.body else { return false };
    let Some(FromItem::Range(rt)) = sel.from.first() else { return false };
    let Some(entry) = usize::try_from(*rt).ok().and_then(|i| i.checked_sub(1)).and_then(|i| sel.range_table.get(i)) else {
        return false;
    };
    matches!(&entry.kind, RangeKind::Relation { oid, pseudo: None, .. } if *oid == target_oid)
}

/// Shift every range-table index at `u`'s query level by `+1` so `*rule_rows*` can sit at index `1`.
fn shift_update_rt(u: &mut crate::ir::BoundUpdate) -> Result<()> {
    fn shift_from(item: &mut FromItem) -> Result<()> {
        match item {
            FromItem::Range(rt) => {
                *rt = rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
            }
            FromItem::Join(j) => {
                shift_from(&mut j.left)?;
                shift_from(&mut j.right)?;
            }
        }
        Ok(())
    }
    u.target_rt = u.target_rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
    if u.old_rt != 0 {
        u.old_rt = u.old_rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
    }
    if u.new_rt != 0 {
        u.new_rt = u.new_rt.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
    }
    for item in &mut u.from {
        shift_from(item)?;
    }
    super::super::rule_walk::walk_update(u, 0, &mut |e, depth| {
        if let ExprKind::Column(c) = &mut e.kind
            && c.levels_up == depth && c.rt_index >= 1 {
                c.rt_index = c.rt_index.checked_add(1).ok_or_else(|| limit_exceeded("too many range entries"))?;
            }
        Ok(false)
    })
}

/// Join an action with the affected rows, if there are any to join, and apply conditions to it.
pub(super) fn attach(action: &mut BoundStatement, source: Option<&Source>, quals: [Option<&BoundExpr>; 2]) -> Result<()> {
    if let BoundStatement::Query(q) = action
        && matches!(q.body, QueryBody::Values(_)) {
            wrap_set_body(q)?;
        }
    let join = |range_table: &mut Vec<RangeEntry>, from: &mut Vec<FromItem>| -> Result<u32> {
        let Some(source) = source else { return Ok(0) };
        range_table.push(source.entry.clone());
        let rt = u32::try_from(range_table.len()).map_err(|_| limit_exceeded("too many range entries"))?;
        from.push(FromItem::Range(rt));
        Ok(rt)
    };
    let filter = |where_: &mut Option<BoundExpr>| {
        for q in quals.into_iter().flatten() {
            *where_ = Some(conjoin(where_.take(), q.clone()));
        }
    };
    let (rt, home) = match action {
        // NOTIFY runs once, whatever the rows and the condition (PG `AddQual` skips it).
        BoundStatement::Notify { .. } => return Ok(()),
        BoundStatement::Update(u) => {
            if let Some(source) = source
                && try_flatten_update_source(u, source, quals[0], quals[1])?
            {
                return Ok(());
            }
            let rt = join(&mut u.range_table, &mut u.from)?;
            filter(&mut u.where_);
            (rt, 0)
        }
        BoundStatement::Delete(d) => {
            let rt = join(&mut d.range_table, &mut d.using)?;
            filter(&mut d.where_);
            (rt, 0)
        }
        BoundStatement::Query(q) => match &mut q.body {
            QueryBody::Select(s) => {
                let rt = join(&mut s.range_table, &mut s.from)?;
                // The rows of a wrapped VALUES or set operation read OLD and NEW laterally, so those come first.
                if source.is_some() && s.range_table.first().is_some_and(|r| r.alias == ACTION_VALUES) {
                    s.from.rotate_right(1);
                }
                filter(&mut s.where_);
                s.has_sublinks = true;
                (rt, 0)
            }
            // Only a SELECT is left here: `wrap_set_body` made a VALUES or set operation one.
            _ => return Err(PgError::internal("rule action query without a SELECT body")),
        },
        BoundStatement::Insert(ins) => {
            as_query_source(ins)?;
            let InsertSource::Query(q) = &mut ins.source else {
                return Err(PgError::internal("rule INSERT action without a query source"));
            };
            let QueryBody::Select(s) = &mut q.body else {
                return Err(unsupported("INSERT from a set operation or VALUES lists as a rule action"));
            };
            let rt = join(&mut s.range_table, &mut s.from)?;
            // The rows of a multi-row VALUES read OLD and NEW laterally, so those come first.
            if source.is_some() && s.range_table.first().is_some_and(|r| r.alias == ACTION_VALUES) {
                s.from.rotate_right(1);
            }
            filter(&mut s.where_);
            s.has_sublinks = true;
            (rt, 1)
        }
        _ => return Err(unsupported("this rule action")),
    };
    source.map_or(Ok(()), |source| source.resolve(action, rt, home))
}

/// Make a VALUES rule action a SELECT over one lateral subquery, so that it can read the affected rows
/// as an action's OLD and NEW do. PG keeps such an action a query too; its rows are discarded, and only
/// its evaluation has effects. A set-operation action is never joined (see `rewrite_one`).
fn wrap_set_body(q: &mut BoundQuery) -> Result<()> {
    if !q.ctes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() {
        return Err(unsupported("a VALUES or set operation rule action with WITH, ORDER BY, LIMIT or OFFSET"));
    }
    let mut sel = BoundSelect::empty();
    let mut columns = Vec::new();
    for (n, c) in (1i16..).zip(&q.output) {
        sel.target_list.push(output(BoundExpr::column(0, 1, n, c.ty), c.name.clone()));
        columns.push(RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() });
    }
    let output = q.output.clone();
    let body = std::mem::replace(&mut q.body, QueryBody::Select(Box::new(BoundSelect::empty())));
    sel.range_table.push(RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(query_of(body, output)) },
        alias: ACTION_VALUES.to_string(),
        columns,
        lateral: true,
        visible: false,
        written_alias: false,
        access: AccessNeeded::default(),
    });
    sel.from.push(FromItem::Range(1));
    q.body = QueryBody::Select(Box::new(sel));
    Ok(())
}

/// Turn a single-row `VALUES` / `DEFAULT VALUES` insert into `INSERT ... SELECT`, which can join.
fn as_query_source(ins: &mut BoundInsert) -> Result<()> {
    let mut sel = BoundSelect::empty();
    match &ins.source {
        InsertSource::Query(_) => return Ok(()),
        InsertSource::Values(rows) if rows.len() > 1 => {
            let types = ins
                .columns
                .iter()
                .map(|a| ins.target.column(*a).map(|c| c.ty).ok_or_else(|| PgError::internal("INSERT column out of range")))
                .collect::<Result<Vec<_>>>()?;
            let rows = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .zip(ins.columns.iter().zip(&types))
                        .map(|(e, (a, ty))| match e.kind {
                            ExprKind::SetToDefault { .. } => column_default(&ins.target, *a, *ty),
                            _ => e.clone(),
                        })
                        .collect()
                })
                .collect();
            let mut columns = Vec::new();
            for (n, (ty, a)) in (1i16..).zip(types.iter().zip(&ins.columns)) {
                let name = ins.target.column(*a).map_or_else(String::new, |c| c.name.clone());
                sel.target_list.push(output(BoundExpr::column(0, 1, n, *ty), name.clone()));
                columns.push(RangeColumn { name, ty: *ty, dropped: false, mark: Default::default() });
            }
            let output = types.iter().map(|t| OutputColumn { name: "column".into(), ty: *t, origin: None }).collect();
            let values = query_of(QueryBody::Values(BoundValues { types, rows }), output);
            sel.range_table.push(RangeEntry {
                kind: RangeKind::Subquery { query: Box::new(values) },
                alias: ACTION_VALUES.to_string(),
                columns,
                lateral: true,
                visible: false,
                written_alias: false,
                access: AccessNeeded::default(),
            });
            sel.from.push(FromItem::Range(1));
        }
        InsertSource::Values(rows) => {
            let Some(row) = rows.first() else {
                return Err(PgError::internal("INSERT VALUES without a row"));
            };
            for (e, a) in row.iter().zip(&ins.columns) {
                let column = ins.target.column(*a).ok_or_else(|| PgError::internal("INSERT column out of range"))?;
                let expr = match e.kind {
                    ExprKind::SetToDefault { .. } => column_default(&ins.target, *a, column.ty),
                    _ => e.clone(),
                };
                sel.target_list.push(output(expr, column.name.clone()));
            }
        }
        InsertSource::DefaultValues => {
            // An identity column GENERATED ALWAYS takes its value from its sequence, as PG's DEFAULT VALUES
            // leaves it out of the column list; naming it would be a non-DEFAULT value.
            for c in ins.target.columns.iter().filter(|c| {
                !c.dropped && c.generated.is_none() && !matches!(c.identity, Some(IdentityKind::Always))
            }) {
                sel.target_list.push(output(column_default(&ins.target, c.attnum, c.ty), c.name.clone()));
                ins.columns.push(c.attnum);
            }
        }
    }
    let output = sel
        .target_list
        .iter()
        .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: None })
        .collect();
    ins.source = InsertSource::Query(Box::new(query_of(QueryBody::Select(Box::new(sel)), output)));
    Ok(())
}

/// `expr` moved `by` query levels deeper.
pub(in super::super) fn deepen(mut expr: BoundExpr, by: u32) -> Result<BoundExpr> {
    if by > 0 {
        walk_expr(&mut expr, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind
                && c.levels_up >= depth {
                    c.levels_up += by;
                }
            Ok(false)
        })?;
    }
    Ok(expr)
}

/// The statement itself, limited to the rows no conditional INSTEAD rule takes.
pub(super) fn restrict(mut stmt: BoundStatement, source: &Source, conditions: Vec<BoundExpr>) -> Result<BoundStatement> {
    if conditions.is_empty() {
        return Ok(stmt);
    }
    let not_true = |arg: BoundExpr| BoundExpr {
        ty: pgarbor_types::TypeId::BOOL,
        kind: ExprKind::BooleanTest(Box::new(BooleanTest { arg, test: BoolTestKind::IsNotTrue })),
        collation: 0,
    };
    let width = source.width;
    match &mut stmt {
        BoundStatement::Insert(ins) => {
            // SELECT <new columns> FROM <rows> WHERE (cond) IS NOT TRUE
            let mut sel = BoundSelect::empty();
            sel.range_table = vec![source.entry.clone()];
            sel.from = vec![FromItem::Range(1)];
            sel.has_sublinks = true;
            for q in conditions {
                let mut q = not_true(q);
                walk_expr(&mut q, 0, &mut |e, depth| {
                    if let ExprKind::Column(c) = &mut e.kind
                        && (c.rt_index == OLD_MARK || c.rt_index == NEW_MARK) {
                            if c.attnum == 0 {
                                let new = c.rt_index == NEW_MARK;
                                e.kind = ExprKind::Row(Box::new(source.whole_row(new, 1, depth)?));
                                return Ok(true);
                            }
                            if c.attnum < 0 {
                                c.attnum = source.system_column(c.attnum)?;
                            } else if c.rt_index == NEW_MARK {
                                c.attnum += width;
                            }
                            c.rt_index = 1;
                            c.levels_up = depth;
                        }
                    Ok(false)
                })?;
                sel.where_ = Some(conjoin(sel.where_.take(), q));
            }
            let mut columns = Vec::new();
            for c in ins.target.columns.iter().filter(|c| !c.dropped && c.generated.is_none()) {
                sel.target_list.push(output(BoundExpr::column(0, 1, width + c.attnum, c.ty), c.name.clone()));
                columns.push(c.attnum);
                if c.identity.is_some() {
                    ins.overriding = Some(Overriding::System);
                }
            }
            let out = sel
                .target_list
                .iter()
                .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: None })
                .collect();
            ins.columns = columns;
            ins.source = InsertSource::Query(Box::new(query_of(QueryBody::Select(Box::new(sel)), out)));
        }
        BoundStatement::Update(_) | BoundStatement::Delete(_) => {
            let (target_rt, assignments, target) = match &stmt {
                BoundStatement::Update(u) => (u.target_rt, u.assignments.clone(), Some(u.target.clone())),
                BoundStatement::Delete(d) => (d.target_rt, Vec::new(), None),
                _ => return Err(PgError::internal("unexpected statement")),
            };
            let mut extra: Option<BoundExpr> = None;
            for q in conditions {
                let mut q = not_true(q);
                walk_expr(&mut q, 0, &mut |e, depth| {
                    let ExprKind::Column(c) = &mut e.kind else { return Ok(false) };
                    if c.rt_index != OLD_MARK && c.rt_index != NEW_MARK {
                        return Ok(false);
                    }
                    let attnum = c.attnum;
                    let new = c.rt_index == NEW_MARK;
                    c.rt_index = target_rt;
                    c.levels_up = depth;
                    if new {
                        if let Some(t) = &target
                            && let Some(generated) = new_generated(t, attnum, target_rt, &assignments, depth)? {
                                *e = generated;
                                return Ok(true);
                            }
                        let value = assignments.iter().find(|a| a.targets.iter().any(|t| t.attnum == attnum));
                        if let Some(a) = value {
                            let value = assigned_value(a, attnum).ok_or_else(set_together_error)?;
                            let replacement = match (&value.kind, &target) {
                                (ExprKind::SetToDefault { .. }, Some(t)) => column_default(t, attnum, e.ty),
                                _ => value.clone(),
                            };
                            *e = deepen(replacement, depth)?;
                            return Ok(true);
                        }
                    }
                    Ok(false)
                })?;
                extra = Some(conjoin(extra, q));
            }
            if let Some(extra) = extra {
                match &mut stmt {
                    BoundStatement::Update(u) => u.where_ = Some(conjoin(u.where_.take(), extra)),
                    BoundStatement::Delete(d) => d.where_ = Some(conjoin(d.where_.take(), extra)),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    Ok(stmt)
}
