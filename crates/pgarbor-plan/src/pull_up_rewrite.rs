//! Join-tree rewrite, replacement, whole-row lifting, and qual-placement helpers for `pull_up`.
use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range, walk_select};
use pgarbor_sql::ir::{
    BoundExpr, BoundSelect, ExprKind, FromItem, JoinItem, JoinKind, RangeEntry, RangeKind, RowExpr,
};

use crate::placeholder::members_of;
use crate::semijoin::{conjunction, ranges_of};
use crate::simplify::split_conjuncts;

use super::{merge_helpers, named, Part, Place, References, Seen};

/// Put `part` in the place of a range entry of `sel`.
pub(super) fn merge(ctx: &crate::context::PlanContext, sel: &mut BoundSelect, part: Part, place: &Place, keep_one_row: bool) -> Result<()> {
    let rt = place.rt;
    let Part { sel: mut sub, mut outputs, same_level } = part;
    if !same_level {
        merge_helpers::absorb_subquery_level(sel, &mut sub, &mut outputs)?;
    }
    let mut members = members_of(&sub.from);
    let entry = sel.range_table.get_mut(rt as usize - 1).ok_or_else(|| PgError::internal("FROM item without a range table entry"))?;
    let names: Vec<String> = entry.columns.iter().map(|c| c.name.clone()).collect();
    let was_lateral = entry.lateral;
    entry.kind = RangeKind::Computed { exprs: Vec::new(), members: members.clone() };
    entry.lateral = false;
    let by_name = named(sel, rt, &outputs, &members);
    let mut computed: Vec<(i16, BoundExpr)> = Vec::new();
    let mut cast_computed: Vec<(i16, BoundExpr)> = Vec::new();
    let mut cast_replace = |e: &mut BoundExpr, depth: u32, at: Seen| -> Result<bool> {
        let ExprKind::Cast(cast) = &e.kind else { return Ok(false) };
        let ExprKind::Column(c) = &cast.arg.kind else { return Ok(false) };
        let Some(idx) = usize::try_from(c.attnum).ok().and_then(|n| n.checked_sub(1)) else { return Ok(false) };
        let Some(output) = outputs.get(idx) else { return Ok(false) };
        if !matches!(output.kind, ExprKind::Const(_)) {
            return Ok(false);
        }
        let stays = match at {
            Seen::Plain => false,
            Seen::Nulled => by_name.nulled[idx],
        } || by_name.always[idx];
        if !stays {
            return Ok(false);
        }
        let cast_expr = BoundExpr {
            collation: e.collation,
            ..BoundExpr::new(
                ExprKind::Cast(Box::new(pgarbor_sql::ir::CastExpr {
                    arg: output.clone(),
                    plan: cast.plan.clone(),
                    form: cast.form,
                })),
                e.ty,
            )
        };
        let Ok(folded) = crate::simplify::simplify_node(ctx, cast_expr) else { return Ok(false) };
        if !matches!(folded.kind, ExprKind::Const(_)) {
            return Ok(false);
        }
        // Keep a separate synthetic PHV attnum for the coerced constant (PG `join:3768, 5752`:
        // `USING` casts an `int4` const to `'1'::bigint` / `'123'::bigint` while un-cast refs stay `int4`).
        let attnum = if let Some((a, _)) = cast_computed.iter().find(|(_, ex)| *ex == folded) {
            *a
        } else {
            let base = i16::try_from(outputs.len()).map_err(|_| PgError::internal("too many subquery output columns"))?;
            let max_used = cast_computed.iter().map(|(a, _)| *a).max().unwrap_or(base).max(base);
            let next = max_used.checked_add(1).ok_or_else(|| PgError::internal("too many subquery computed columns"))?;
            cast_computed.push((next, folded.clone()));
            next
        };
        *e = BoundExpr::column(depth, rt, attnum, folded.ty).collated(folded.collation);
        Ok(true)
    };
    let mut replace = |e: &mut BoundExpr, depth: u32, at: Seen| {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        let attnum = c.attnum;
        let (mut output, stays) = match usize::try_from(attnum).ok().map(|n| n.checked_sub(1)) {
            // All columns: what an outer join adds is no row at all, not one of NULLs.
            Some(None) => {
                let row = RowExpr { args: outputs.clone(), names: names.clone(), explicit_cast: false, join_alias: None, version: None };
                (BoundExpr::new(ExprKind::Row(Box::new(row)), e.ty), at != Seen::Plain || by_name.always.contains(&true))
            }
            Some(Some(i)) => {
                let output = outputs.get(i).ok_or_else(|| PgError::internal("column of a sub-query out of range"))?.clone();
                let stays = match at {
                    Seen::Plain => false,
                    Seen::Nulled => by_name.nulled[i],
                };
                (output, stays || by_name.always[i])
            }
            None => return Err(PgError::internal("column of a sub-query out of range")),
        };
        if stays {
            if !computed.iter().any(|(a, _)| *a == attnum) {
                computed.push((attnum, output));
            }
            return Ok(true);
        }
        if depth > 0 {
            walk_expr(&mut output, 0, &mut |e, below| {
                match &mut e.kind {
                    ExprKind::Column(c) if c.levels_up >= below => {
                        c.levels_up += depth;
                    }
                    ExprKind::SqlValue(pgarbor_sql::ir::SqlValueOp::LostColumn { levels_up, .. }) if *levels_up >= below => {
                        *levels_up += depth;
                    }
                    _ => {}
                }
                Ok(false)
            })?;
        }
        *e = output;
        Ok(true)
    };
    References { rt, f: &mut replace, cast_f: Some(&mut cast_replace) }.select(sel)?;
    if !cast_computed.is_empty() {
        merge_helpers::install_cast_phvs(sel, rt, outputs.len(), cast_computed)?;
    }
    let mut conditions = sub.where_.map(split_conjuncts).unwrap_or_default();
    // A sub-query without FROM has one row, which stands by itself only where a join or a value needs it.
    let alone = matches!(sel.from.as_slice(), [FromItem::Range(_)]);
    let needed_by_phv = sel.range_table.iter().enumerate().any(|(i, e)| {
        i + 1 != rt as usize && matches!(&e.kind, RangeKind::Computed { members, .. } if members.contains(&rt))
    });
    if sub.from.is_empty() && !alone && (place.joined || !computed.is_empty() || keep_one_row || needed_by_phv) {
        members.push(one_row(sel));
        sub.from = members.iter().map(|r| FromItem::Range(*r)).collect();
    }
    let lateral_outer_qual = was_lateral
        && conditions.iter().any(|c| {
            let mut outside = false;
            let _ = walk_expr(&mut c.clone(), 0, &mut |e, depth| {
                outside |= matches!(&e.kind, ExprKind::Column(col) if col.levels_up == depth && !members.contains(&col.rt_index));
                Ok(false)
            });
            outside
        });
    let has_outer_join = {
        fn check(item: &FromItem) -> bool {
            match item {
                FromItem::Range(_) => false,
                FromItem::Join(j) => {
                    matches!(j.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full)
                        || check(&j.left)
                        || check(&j.right)
                }
            }
        }
        sel.from.iter().any(check)
    };
    if (place.full || ((place.joined || has_outer_join) && lateral_outer_qual)) && !conditions.is_empty() {
        // Keep conditions attached to the pulled-up subtree (PG `prepjointree.c:1634-1638`):
        // a full join takes no side conditions, and a lateral subquery's quals referencing
        // an outer relation must not migrate to outer WHERE and wrongly reduce an outer join
        // to an INNER JOIN (`join:5659`).
        let row = one_row(sel);
        let quals = conjunction(std::mem::take(&mut conditions));
        sub.from = sub.from.into_iter().reduce(|left, right| join(left, right, None)).map(|item| join(item, FromItem::Range(row), quals)).into_iter().collect();
    }
    for (i, entry) in sel.range_table.iter_mut().enumerate() {
        if i + 1 == rt as usize {
            entry.kind = RangeKind::Computed { exprs: computed.clone(), members: members.clone() };
        } else if let RangeKind::Computed { members: other, .. } = &mut entry.kind
            && let Some(pos) = other.iter().position(|&m| m == rt)
        {
            other.remove(pos);
            for &m in &members {
                if !other.contains(&m) {
                    other.push(m);
                }
            }
        }
    }

    let mut new = Some((sub.from, conditions));
    let mut quals: Vec<BoundExpr> = sel.where_.take().map(split_conjuncts).unwrap_or_default();
    let mut from = Vec::with_capacity(sel.from.len());
    for item in std::mem::take(&mut sel.from) {
        if let (FromItem::Range(r), Some((items, conditions))) = (&item, &mut new)
            && *r == rt
        {
            from.append(items);
            // Prepend pulled-up subquery quals to match PG `pull_up_simple_subquery` (`join:9226, 9240`).
            conditions.append(&mut quals);
            quals = std::mem::take(conditions);
            new = None;
            continue;
        }
        if let Some((items, _)) = &mut new
            && items.len() > 2
            && !matches!(item, FromItem::Range(r) if r == rt)
        {
            group_computed_lists(&sel.range_table, items);
        }
        from.extend(put(item, rt, &mut new, &mut quals));
    }
    sel.from = from;
    sel.where_ = conjunction(quals);
    Ok(())
}

/// Nest contiguous FROM items belonging to a pulled-up subquery's `RangeKind::Computed` member list
/// (inner lists first) before `put` folds a pulled-up subquery into a join tree, preserving
/// `from_collapse_limit` boundaries (`join:4642, 4651`).
fn group_computed_lists(entries: &[RangeEntry], items: &mut Vec<FromItem>) {
    let mut lists: Vec<&Vec<u32>> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            RangeKind::Computed { members, .. } if members.len() >= 2 => Some(members),
            _ => None,
        })
        .collect();
    lists.sort_by_key(|members| members.len());
    for members in lists {
        let inside = |item: &FromItem| {
            let mut rels = Vec::new();
            ranges_of(item, &mut rels);
            !rels.is_empty() && rels.iter().all(|r| members.contains(r))
        };
        let Some(start) = items.iter().position(inside) else { continue };
        let count = items.iter().skip(start).take_while(|item| inside(item)).count();
        if count < 2 || count == items.len() {
            continue;
        }
        let part: Vec<FromItem> = items.drain(start..start + count).collect();
        if let Some(nested) = part.into_iter().reduce(|left, right| join(left, right, None)) {
            items.insert(start, nested);
        }
    }
}

pub(super) fn enclosing_preserved_join_members(from: &[FromItem], rt: u32) -> Option<Vec<u32>> {
    fn visit(item: &FromItem, rt: u32) -> Option<Vec<u32>> {
        let FromItem::Join(j) = item else { return None };
        if let Some(inner) = visit(&j.left, rt).or_else(|| visit(&j.right, rt)) {
            return Some(inner);
        }
        if crate::placeholder::nulled_within(item, rt) == Some(false) {
            let mut members = Vec::new();
            collect_range_ids(item, &mut members);
            return (members.len() > 1).then_some(members);
        }
        None
    }
    fn collect_range_ids(item: &FromItem, out: &mut Vec<u32>) {
        match item {
            FromItem::Range(r) => {
                if !out.contains(r) {
                    out.push(*r);
                }
            }
            FromItem::Join(j) => {
                collect_range_ids(&j.left, out);
                collect_range_ids(&j.right, out);
            }
        }
    }
    from.iter().find_map(|item| visit(item, rt))
}

fn join(left: FromItem, right: FromItem, quals: Option<BoundExpr>) -> FromItem {
    FromItem::Join(Box::new(JoinItem { kind: JoinKind::Inner, left, right, quals, using: Vec::new(), using_alias: None, alias: None }))
}

/// A new range entry of `sel` for the row of a sub-query without `FROM`.
pub(super) fn one_row(sel: &mut BoundSelect) -> u32 {
    sel.range_table.push(crate::one_row::entry());
    sel.range_table.len() as u32
}

/// Replace `null_unless_join_row` whole-row wrappers (`CASE WHEN (r1.* IS NULL AND r2.* IS NULL ...) THEN NULL::record ELSE ROW(...) END`)
/// with a `PlaceHolderVar` (`RangeKind::Computed`) evaluated at the join's member rels (`join:3660, 3709, 3804, 3836, 3877`).
/// Matching PG 18.7, this avoids emitting `CASE WHEN ... IS NOT DISTINCT FROM NULL` wrappers and keeps
/// join-whole-row evaluation at the join node itself rather than pulling `tableoid` or child rows upward.
pub(super) fn lift_join_whole_rows(sel: &mut BoundSelect) -> Result<bool> {
    let orig_len = sel.range_table.len();
    let mut added: Vec<RangeEntry> = Vec::new();
    let mut changed = false;
    let from_snapshot = sel.from.clone();
    let mut visit = |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        let Some((mut present, mut row_expr, alias)) = match_null_unless_join_row(e, depth, orig_len) else {
            return Ok(false);
        };
        if let Some(join_members) = find_join_alias_members(&from_snapshot, &alias, &present) {
            for m in join_members {
                if !present.contains(&m) {
                    present.push(m);
                }
            }
        }
        if depth > 0 {
            let mut has_local = false;
            let _ = walk_expr(&mut row_expr, 0, &mut |x, d| {
                if let ExprKind::Column(c) = &x.kind
                    && c.levels_up >= d && c.levels_up < d + depth {
                        has_local = true;
                    }
                Ok(false)
            });
            if has_local {
                return Ok(false);
            }
            walk_expr(&mut row_expr, 0, &mut |x, d| {
                if let ExprKind::Column(c) = &mut x.kind && c.levels_up >= d + depth {
                    c.levels_up -= depth;
                }
                Ok(false)
            })?;
        }
        let ph_rt = (orig_len + added.len() + 1) as u32;
        let row_ty = e.ty;
        added.push(RangeEntry {
            kind: RangeKind::Computed { exprs: vec![(1, row_expr)], members: present },
            alias: String::new(),
            written_alias: false,
            columns: vec![pgarbor_sql::ir::RangeColumn {
                name: String::new(),
                ty: row_ty,
                dropped: false,
                mark: Default::default(),
            }],
            lateral: false,
            visible: false,
            access: Default::default(),
        });
        *e = BoundExpr::column(depth, ph_rt, 1, row_ty);
        changed = true;
        Ok(true)
    };
    let mut from = std::mem::take(&mut sel.from);
    for item in &mut from {
        walk_from(item, 0, &mut visit)?;
    }
    let mut range_table = std::mem::take(&mut sel.range_table);
    walk_range(&mut range_table, 0, &mut visit)?;
    walk_select(sel, 0, &mut visit)?;
    sel.from = from;
    sel.range_table = range_table;
    sel.range_table.extend(added);
    Ok(changed)
}

fn find_join_alias_members(from: &[FromItem], alias: &str, present: &[u32]) -> Option<Vec<u32>> {
    for item in from {
        let FromItem::Join(j) = item else { continue };
        if j.alias.as_ref().is_some_and(|a| a.name == alias) {
            let mut members = Vec::new();
            ranges_of(item, &mut members);
            if present.iter().all(|p| members.contains(p)) {
                return Some(members);
            }
        }
        if let Some(found) = find_join_alias_members(std::slice::from_ref(&j.left), alias, present)
            .or_else(|| find_join_alias_members(std::slice::from_ref(&j.right), alias, present))
        {
            return Some(found);
        }
    }
    None
}

fn match_null_unless_join_row(e: &BoundExpr, depth: u32, rt_len: usize) -> Option<(Vec<u32>, BoundExpr, String)> {
    let ExprKind::Case(case) = &e.kind else { return None };
    if case.arg.is_some() || case.arms.len() != 1 {
        return None;
    }
    let arm = &case.arms[0];
    if !matches!(&arm.result.kind, ExprKind::Const(pgarbor_types::Datum::Null)) || arm.result.ty != e.ty {
        return None;
    }
    let default = case.default.as_deref()?;
    let ExprKind::Row(row) = &default.kind else { return None };
    let alias = row.join_alias.clone()?;
    if default.ty != e.ty {
        return None;
    }
    let mut present = Vec::new();
    fn collect_whole_row_nulls(expr: &BoundExpr, depth: u32, rt_len: usize, out: &mut Vec<u32>) -> bool {
        match &expr.kind {
            ExprKind::Bool(b) if b.op == pgarbor_sql::ir::BoolOp::And => {
                b.args.iter().all(|a| collect_whole_row_nulls(a, depth, rt_len, out))
            }
            ExprKind::NullTest(nt) if nt.is_null && !nt.row_semantics => {
                let ExprKind::Column(c) = &nt.arg.kind else { return false };
                if c.levels_up != depth || c.attnum != 0 || c.rt_index == 0 || c.rt_index as usize > rt_len {
                    return false;
                }
                if !out.contains(&c.rt_index) {
                    out.push(c.rt_index);
                }
                true
            }
            _ => false,
        }
    }
    if !collect_whole_row_nulls(&arm.cond, depth, rt_len, &mut present) || present.is_empty() {
        return None;
    }
    // Include any same-level range entries referenced by the row's columns so the synthetic PHV
    // covers every member of the join (e.g. `v CROSS JOIN i8` where `null_unless_join_row` only
    // tested `v.*`).
    let mut row_clone = default.clone();
    let _ = walk_expr(&mut row_clone, 0, &mut |x, d| {
        if let ExprKind::Column(c) = &x.kind
            && c.levels_up == d + depth
            && c.rt_index > 0
            && (c.rt_index as usize) <= rt_len
            && !present.contains(&c.rt_index)
        {
            present.push(c.rt_index);
        }
        Ok(false)
    });
    Some((present, default.clone(), alias))
}

/// Whether a condition of an outer join, or of a join below one, names a relation of a query above (PG
/// `jointree_contains_lateral_outer_refs`). Merged into that query it would leave the join it belongs to and filter the
/// rows the join has to keep.
pub(super) fn outer_join_reads_outside(item: &FromItem, restricted: bool) -> Result<bool> {
    pgarbor_common::stack::check()?;
    let FromItem::Join(j) = item else { return Ok(false) };
    let restricted = restricted || j.kind != JoinKind::Inner;
    let mut outside = false;
    if let Some(quals) = j.quals.as_ref().filter(|_| restricted) {
        walk_expr(&mut quals.clone(), 0, &mut |e, depth| {
            outside |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth);
            Ok(false)
        })?;
    }
    Ok(outside || outer_join_reads_outside(&j.left, restricted)? || outer_join_reads_outside(&j.right, restricted)?)
}

pub(super) fn reads_outside(entry: &RangeEntry) -> Result<bool> {
    let mut outside = false;
    walk_range(std::slice::from_mut(&mut entry.clone()), 0, &mut |e, depth| {
        outside |= matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth);
        Ok(false)
    })?;
    Ok(outside)
}

/// `item` with the new items in the place of entry `rt`, `None` if nothing is left of it. Their conditions go to the
/// closest join that may test them, or to `above`.
pub(crate) fn put(item: FromItem, rt: u32, new: &mut Option<(Vec<FromItem>, Vec<BoundExpr>)>, above: &mut Vec<BoundExpr>) -> Option<FromItem> {
    match item {
        FromItem::Range(r) if r == rt => {
            let (items, mut conditions) = new.take()?;
            if items.len() > 1 && conditions.iter().any(BoundExpr::is_false_const) {
                let (falses, rest): (Vec<_>, Vec<_>) = conditions.into_iter().partition(BoundExpr::is_false_const);
                conditions = rest;
                let quals = conjunction(falses);
                let mut iter = items.into_iter();
                let first = iter.next()?;
                let last = iter.next()?;
                let mut joined = join(first, last, quals);
                for next in iter {
                    joined = join(joined, next, None);
                }
                conditions.append(above);
                *above = conditions;
                return Some(joined);
            }
            conditions.append(above);
            *above = conditions;
            items.into_iter().reduce(|left, right| join(left, right, None))
        }
        FromItem::Range(_) => Some(item),
        FromItem::Join(j) => {
            let JoinItem { kind, left, right, quals, using, using_alias, alias } = *j;
            let (mut of_left, mut of_right) = (Vec::new(), Vec::new());
            let left = put(left, rt, new, &mut of_left);
            let right = put(right, rt, new, &mut of_right);
            let mut own: Vec<BoundExpr> = quals.map(split_conjuncts).unwrap_or_default();
            // An outer or anti join keeps the rows of one side that match nothing, so that side is tested above it.
            // Prepend pulled-up child quals before own/above quals to match PG (`join:9226, 9240`).
            if matches!(kind, JoinKind::Left | JoinKind::Anti) {
                of_left.append(above);
                *above = of_left;
            } else {
                of_left.append(&mut own);
                own = of_left;
            }
            if kind == JoinKind::Right {
                of_right.append(above);
                *above = of_right;
            } else {
                of_right.append(&mut own);
                own = of_right;
            }
            match (left, right) {
                (Some(left), Some(right)) => {
                    Some(FromItem::Join(Box::new(JoinItem { kind, left, right, quals: conjunction(own), using, using_alias, alias })))
                }
                (left, right) => {
                    own.append(above);
                    *above = own;
                    left.or(right)
                }
            }
        }
    }
}
