//! Helpers extracted from `pull_up::merge` for absorbing subquery range entries and installing
//! coerced constant placeholder variables.
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range, walk_select};
use pgarbor_sql::ir::{BoundExpr, BoundSelect, ExprKind, RangeEntry, RangeKind};

use pgarbor_common::Result;

use super::{enclosing_preserved_join_members, reads_outside, shift_ranges};

/// Merge `sub`'s range table, expressions, and sublink flag into `sel` when pulling up across a
/// query level boundary.
pub(super) fn absorb_subquery_level(
    sel: &mut BoundSelect,
    sub: &mut BoundSelect,
    outputs: &mut [BoundExpr],
) -> Result<()> {
    let added = sel.range_table.len() as u32;
    for entry in &mut sub.range_table {
        entry.lateral |= reads_outside(entry)?;
        if let RangeKind::Computed { members, .. } = &mut entry.kind {
            members.iter_mut().for_each(|m| *m += added);
        }
    }
    let mut moved = |e: &mut BoundExpr, depth: u32| {
        match &mut e.kind {
            ExprKind::Column(c) => {
                if c.levels_up == depth {
                    c.rt_index += added;
                } else if c.levels_up > depth {
                    c.levels_up -= 1;
                }
            }
            ExprKind::SqlValue(pgarbor_sql::ir::SqlValueOp::LostColumn {
                rt_index,
                levels_up,
                ..
            }) => {
                if *levels_up == depth {
                    *rt_index += added;
                } else if *levels_up > depth {
                    *levels_up -= 1;
                }
            }
            _ => {}
        }
        Ok(false)
    };
    walk_range(&mut sub.range_table, 0, &mut moved)?;
    for item in &mut sub.from {
        walk_from(item, 0, &mut moved)?;
        shift_ranges(item, added);
    }
    for e in outputs.iter_mut().chain(&mut sub.where_) {
        walk_expr(e, 0, &mut moved)?;
    }
    sel.range_table.append(&mut sub.range_table);
    sel.has_sublinks |= sub.has_sublinks;
    Ok(())
}

/// Place coerced constant PHVs (e.g. `USING` casting `int4` const to `'1'::bigint` /
/// `'123'::bigint`) at the innermost enclosing join that preserves `rt`, matching PG
/// `join:3770, 5761`.
pub(super) fn install_cast_phvs(
    sel: &mut BoundSelect,
    rt: u32,
    output_len: usize,
    cast_computed: Vec<(i16, BoundExpr)>,
) -> Result<()> {
    let join_members =
        enclosing_preserved_join_members(&sel.from, rt).unwrap_or_else(|| vec![rt]);
    let fresh_rt = sel.range_table.len() as u32 + 1;
    sel.range_table.push(RangeEntry {
        alias: "*PHV*".into(),
        written_alias: false,
        visible: false,
        kind: RangeKind::Computed { exprs: cast_computed, members: join_members },
        columns: Vec::new(),
        lateral: false,
        access: pgarbor_sql::ir::AccessNeeded::default(),
    });
    let att_start = i16::try_from(output_len).unwrap_or(i16::MAX);
    let mut rebind = |e: &mut BoundExpr, depth: u32| {
        if let ExprKind::Column(c) = &mut e.kind
            && c.levels_up == depth
            && c.rt_index == rt
            && c.attnum > att_start
        {
            c.rt_index = fresh_rt;
        }
        Ok(false)
    };
    for item in &mut sel.from {
        walk_from(item, 0, &mut rebind)?;
    }
    walk_range(&mut sel.range_table, 0, &mut rebind)?;
    walk_select(sel, 0, &mut rebind)?;
    Ok(())
}
