//! Join aliases, `(a JOIN b) AS j (x, y)`: the column names of the join (PG `set_join_column_names`)
//! and the references that must go through them. References are bound to the input columns, so a
//! column of a relation under an aliased join is printed as a column of the outermost such join.

use super::query::{collect_range_leaves, unique_name, using_name};
use crate::ir::{BoundExpr, ColumnMark, ExprKind, FromItem, JoinItem, RangeColumn, RangeEntry};

/// A column of a range-table entry: `(rt_index, attnum)`.
pub(crate) type ColumnId = (u32, u32);

/// A join column: every input column it reads (two for a `USING` column), and its name.
type JoinColumn = (Vec<ColumnId>, String);

/// The column a join column reads: the first column of this level in its value.
pub(crate) fn first_column(value: &BoundExpr) -> Option<ColumnId> {
    let mut found = None;
    value.walk(&mut |e| {
        if found.is_none() {
            if let ExprKind::Column(c) = &e.kind {
                if c.levels_up == 0 {
                    found = u32::try_from(c.attnum).ok().map(|attnum| (c.rt_index, attnum));
                }
            }
        }
        found.is_none()
    });
    found
}

/// The columns a column alias list of the join `item` counts over, in order, each with the input
/// columns it reads. A column added after the stored text was written has no place in the list, and
/// one dropped since keeps its place.
pub(crate) fn alias_slots(item: &FromItem, rt: &[RangeEntry]) -> Vec<Vec<ColumnId>> {
    let listed = |c: &RangeColumn| match c.mark {
        ColumnMark::DroppedSince => true,
        ColumnMark::Newer | ColumnMark::Gone => false,
        _ => !c.dropped,
    };
    let cols: Vec<Vec<String>> = rt
        .iter()
        .map(|e| e.columns.iter().map(|c| if listed(c) { "?".to_string() } else { String::new() }).collect())
        .collect();
    columns_of(item, rt, &cols, &mut Vec::new()).into_iter().map(|(ids, _)| ids).collect()
}

/// One aliased join of a query level.
pub(crate) struct JoinNames {
    pub(crate) alias: String,
    /// The alias as this query prints it, unique among the range table names.
    pub(crate) refname: String,
    pub(crate) leaves: Vec<u32>,
    columns: Vec<JoinColumn>,
    /// The column alias list, when some name differs from the one the input gives.
    pub(crate) printed: Option<Vec<String>>,
}

impl JoinNames {
    pub(crate) fn column(&self, id: ColumnId) -> Option<&str> {
        self.columns.iter().find(|(c, _)| c.contains(&id)).map(|(_, name)| name.as_str())
    }
}

/// Whether the column appeared below the join after the query was written.
fn is_added(rt: &[RangeEntry], (r, a): ColumnId) -> bool {
    let entry = (r as usize).checked_sub(1).and_then(|i| rt.get(i));
    let column = entry.and_then(|e| e.columns.get((a as usize).checked_sub(1)?));
    column.is_none_or(|c| c.mark == ColumnMark::Newer)
}

/// The aliased joins of a level, inner ones before the joins around them.
pub(crate) fn join_names(from: &[FromItem], rt: &[RangeEntry], cols: &[Vec<String>]) -> Vec<JoinNames> {
    let mut out = Vec::new();
    for item in from {
        columns_of(item, rt, cols, &mut out);
    }
    out
}

fn columns_of(
    item: &FromItem,
    rt: &[RangeEntry],
    cols: &[Vec<String>],
    out: &mut Vec<JoinNames>,
) -> Vec<JoinColumn> {
    let join: &JoinItem = match item {
        FromItem::Range(idx) => {
            let names = (*idx as usize).checked_sub(1).and_then(|i| cols.get(i));
            return names
                .into_iter()
                .flatten()
                .zip(1u32..)
                .filter(|(name, _)| !name.is_empty())
                .map(|(name, attnum)| (vec![(*idx, attnum)], name.clone()))
                .collect();
        }
        FromItem::Join(join) => join,
    };
    let mut left = columns_of(&join.left, rt, cols, out);
    let mut right = columns_of(&join.right, rt, cols, out);
    let mut columns = Vec::with_capacity(left.len() + right.len());
    for (name, _) in &join.using {
        let shown = using_name(join, name, rt, cols);
        let mut ids = Vec::new();
        for side in [&mut left, &mut right] {
            let merged = side.iter().position(|(ids, _)| {
                ids.iter().any(|(r, a)| {
                    let entry = (*r as usize).checked_sub(1).and_then(|i| rt.get(i));
                    let column = entry.and_then(|e| e.columns.get((*a as usize).checked_sub(1)?));
                    column.is_some_and(|c| c.name == *name)
                })
            });
            if let Some(at) = merged {
                ids.extend(side.remove(at).0);
            }
        }
        if !ids.is_empty() {
            columns.push((ids, shown));
        }
    }
    columns.extend(left);
    columns.extend(right);
    let Some(alias) = &join.alias else { return columns };
    let mut changed = false;
    let mut taken: Vec<String> = Vec::with_capacity(columns.len());
    // The columns the view was written with choose their names first; added ones keep away from them.
    let added: Vec<bool> = columns.iter().map(|(ids, _)| ids.iter().all(|id| is_added(rt, *id))).collect();
    for pass in [false, true] {
        for ((ids, name), _) in columns.iter_mut().zip(&added).filter(|(_, added)| **added == pass) {
            let given = alias.columns.iter().find(|(c, _)| ids.contains(c)).map(|(_, given)| given);
            let chosen = unique_name(given.unwrap_or(name), |n| taken.iter().any(|t| t == n));
            changed |= chosen != *name;
            taken.push(chosen.clone());
            *name = chosen;
        }
    }
    let taken: Vec<String> = columns.iter().map(|(_, name)| name.clone()).collect();
    let mut leaves = Vec::new();
    collect_range_leaves(item, &mut leaves);
    out.push(JoinNames {
        alias: alias.name.clone(),
        refname: alias.name.clone(),
        leaves,
        columns: columns.clone(),
        printed: changed.then_some(taken),
    });
    columns
}
