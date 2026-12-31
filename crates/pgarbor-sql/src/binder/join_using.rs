//! `USING` and `NATURAL` column matching and output assembly for joins.
//!
//! Extracted from `join.rs` to keep both modules concise.
use pgarbor_common::{PgError, Result, SqlState};

use super::super::coerce;
use super::super::context::{Binder, BoundArg};
use super::super::expr_ops;
use super::super::scope::{self, AccessKind, NsColumn};
use crate::diag;
use crate::ir::{BoundExpr, ExprKind, JoinKind};

/// A USING column name (already case-folded) with the position of its identifier.
pub(super) type UsingName = (String, Option<u32>);

/// `NATURAL`: the common column names, in left-side order (PG builds the same USING list).
/// Empty when the sides share no column, which makes the join a cross join.
pub(super) fn natural_names(left: &[NsColumn], right: &[NsColumn]) -> Vec<UsingName> {
    let mut names: Vec<UsingName> = Vec::new();
    for c in left.iter().filter(|c| !c.dropped) {
        if names.iter().any(|(n, _)| *n == c.name) {
            continue;
        }
        if right.iter().any(|r| !r.dropped && r.name == c.name) {
            names.push((c.name.clone(), None));
        }
    }
    names
}

/// Result of the USING/NATURAL column matching.
struct UsingOutcome {
    /// `l.c = r.c` per USING column, in USING order.
    quals: Vec<BoundExpr>,
    /// Merged join columns, in USING order.
    merged: Vec<NsColumn>,
    /// Which left / right input columns were merged (and so are not repeated in the output).
    left_used: Vec<bool>,
    right_used: Vec<bool>,
}

/// USING / NATURAL: build the quals and the merged columns, then the output column list.
pub(super) fn finish_using(
    b: &mut Binder,
    kind: JoinKind,
    names: &[UsingName],
    left: &[NsColumn],
    right: &[NsColumn],
) -> Result<(Option<BoundExpr>, Vec<NsColumn>)> {
    let UsingOutcome { quals, merged, left_used, right_used } = bind_using(b, kind, names, left, right)?;
    let qual = if quals.is_empty() { None } else { Some(BoundExpr::and_all(quals)) };
    let output = assemble_using_output(merged, left, right, &left_used, &right_used);
    Ok((qual, output))
}

fn bind_using(
    b: &mut Binder,
    kind: JoinKind,
    names: &[UsingName],
    left: &[NsColumn],
    right: &[NsColumn],
) -> Result<UsingOutcome> {
    let mut outcome = UsingOutcome {
        quals: Vec::new(),
        merged: Vec::new(),
        left_used: vec![false; left.len()],
        right_used: vec![false; right.len()],
    };
    let mut seen: Vec<&str> = Vec::new();
    for (name, pos) in names {
        let pos = *pos;
        if seen.contains(&name.as_str()) {
            return Err(with_pos(duplicate_using_error(name), pos));
        }
        seen.push(name.as_str());

        let li = find_common(left, name, "left", pos)?;
        let ri = find_common(right, name, "right", pos)?;
        let lexpr = column_expr(left, li)?;
        let rexpr = column_expr(right, ri)?;

        // PG transformJoinUsingClause: the equality is resolved on the original column types.
        let qual = expr_ops::make_op(
            b,
            "=",
            Some(BoundArg::new(lexpr.clone(), pos)),
            BoundArg::new(rexpr.clone(), pos),
            pos,
        )?;
        mark_select_access(b, &lexpr)?;
        mark_select_access(b, &rexpr)?;

        // PG buildMergedJoinVar: the merged column has the common type of the two inputs.
        let args = vec![BoundArg::new(lexpr.clone(), pos), BoundArg::new(rexpr.clone(), pos)];
        let (coerced, common) = coerce::coerce_to_common(b, args, "JOIN/USING")?;
        let mut coerced = coerced;
        let rc = coerced
            .pop()
            .ok_or_else(|| PgError::internal("binder: JOIN/USING lost a coerced argument"))?;
        let lc = coerced
            .pop()
            .ok_or_else(|| PgError::internal("binder: JOIN/USING lost a coerced argument"))?;
        let (sl, sr, lh, rh) = (lc == lexpr, rc == rexpr, left.get(li).is_some_and(|c| c.hidden_from_star), right.get(ri).is_some_and(|c| c.hidden_from_star));
        let (value, hidden_from_star) = match kind {
            // PG `buildMergedJoinVar`: an inner join reads whichever side needs no coercion.
            JoinKind::Inner if !sl && sr => (rc, rh),
            JoinKind::Inner | JoinKind::Left | JoinKind::Semi | JoinKind::Anti => (lc, sl && lh),
            JoinKind::Right => (rc, sr && rh),
            JoinKind::Full => (BoundExpr::new(ExprKind::Coalesce(vec![lc, rc]), common), false),
        };

        mark_used(&mut outcome.left_used, li);
        mark_used(&mut outcome.right_used, ri);
        outcome.quals.push(qual);
        outcome.merged.push(NsColumn { name: name.clone(), expr: value, dropped: false, hidden_from_star });
    }
    Ok(outcome)
}

/// Find the single non-dropped column called `name` on one side of a USING.
pub(super) fn find_common(cols: &[NsColumn], name: &str, side: &str, pos: Option<u32>) -> Result<usize> {
    let mut found: Option<usize> = None;
    let mut count = 0usize;
    for (i, c) in cols.iter().enumerate() {
        if !c.dropped && c.name == name {
            count += 1;
            if found.is_none() {
                found = Some(i);
            }
        }
    }
    match (count, found) {
        (1, Some(i)) => Ok(i),
        // PostgreSQL raises this from the join's transformation without a cursor position.
        (0, _) => Err(diag::using_column_missing(name, side, None)),
        _ => Err(diag::using_column_ambiguous(name, side, pos)),
    }
}

fn column_expr(cols: &[NsColumn], idx: usize) -> Result<BoundExpr> {
    cols.get(idx)
        .map(|c| c.expr.clone())
        .ok_or_else(|| PgError::internal("binder: JOIN USING column index out of range"))
}

fn mark_used(used: &mut [bool], idx: usize) {
    if let Some(flag) = used.get_mut(idx) {
        *flag = true;
    }
}

/// Output list of a USING/NATURAL join: merged columns first, then the unmerged left columns,
/// then the unmerged right columns (module docs, step 4).
pub(super) fn assemble_using_output(
    merged: Vec<NsColumn>,
    left: &[NsColumn],
    right: &[NsColumn],
    left_used: &[bool],
    right_used: &[bool],
) -> Vec<NsColumn> {
    let mut out = merged;
    push_unused(&mut out, left, left_used);
    push_unused(&mut out, right, right_used);
    out
}

fn push_unused(out: &mut Vec<NsColumn>, cols: &[NsColumn], used: &[bool]) {
    for (i, c) in cols.iter().enumerate() {
        let is_used = used.get(i).copied().unwrap_or(false);
        if !c.dropped && !is_used {
            out.push(c.clone());
        }
    }
}

/// Record a select-privilege need for every column variable (of the innermost query) in `e`.
fn mark_select_access(b: &mut Binder, e: &BoundExpr) -> Result<()> {
    let mut refs: Vec<(u32, i16)> = Vec::new();
    e.walk(&mut |n: &BoundExpr| {
        if let ExprKind::Column(c) = &n.kind
            && c.levels_up == 0 {
                refs.push((c.rt_index, c.attnum));
            }
        true
    });
    let scope = b.scope_mut()?;
    for (rt, attnum) in refs {
        if let Some(entry) = scope.range_table.get_mut((rt as usize).wrapping_sub(1)) {
            scope::mark_access(&mut entry.access, AccessKind::Select, attnum);
        }
    }
    Ok(())
}

pub(super) fn duplicate_using_error(name: &str) -> PgError {
    PgError::new(
        SqlState::DUPLICATE_COLUMN,
        format!("column name \"{name}\" appears more than once in USING clause"),
    )
}

fn with_pos(e: PgError, pos: Option<u32>) -> PgError {
    match pos {
        Some(p) => e.with_position(p),
        None => e,
    }
}
