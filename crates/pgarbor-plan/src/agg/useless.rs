//! Grouping keys that other keys determine (PG `remove_useless_groupby_columns`).

use pgarbor_catalog::index_am;
use pgarbor_catalog::model::RelKind;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::context::PlannerState;
use crate::logical::{LogicalAggregate, ScanSource};
use crate::narrow::scan_of;

/// The positions among the group keys of the columns of a table that has all columns of a unique index among the keys,
/// but those of the index. Rows that agree on the rest of the keys agree on them.
pub(super) fn dependent_keys(st: &PlannerState, a: &LogicalAggregate) -> Vec<usize> {
    if a.grouping_sets.is_some() || a.group_exprs.len() < 2 {
        return Vec::new();
    }
    let column = |e: &BoundExpr| match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some((c.rt_index, c.attnum)),
        _ => None,
    };
    let columns: Vec<(usize, u32, i16)> =
        a.group_exprs.iter().enumerate().filter_map(|(i, e)| column(e).map(|(rt, n)| (i, rt, n))).collect();
    let mut tables: Vec<u32> = columns.iter().map(|c| c.1).collect();
    tables.sort_unstable();
    tables.dedup();
    let mut out = Vec::new();
    for rt in tables {
        let of_table = || columns.iter().filter(move |c| c.1 == rt);
        let Some(scan) = scan_of(&a.input, rt) else { continue };
        let ScanSource::Table { table, is_virtual: false } = &scan.source else { continue };
        let snapshot = st.ctx.env.snapshot();
        let Some(relation) = snapshot.relation(table.oid) else { continue };
        // The unique index of an inheritance parent does not hold over its children.
        if st.is_inherit_scan(a.input.level, rt) && relation.kind != RelKind::PartitionedTable {
            continue;
        }
        let not_null = |n: i16| {
            relation.columns.iter().any(|c| c.attnum == n && c.not_null) && snapshot.not_null_proven(table.oid, n)
        };
        let grouped = |n: i16| of_table().any(|c| c.2 == n);
        // A unique index tells rows apart as its own collations do, which must say what the grouping's say.
        let agrees = |n: i16, unique| {
            of_table().filter(|c| c.2 == n).all(|c| a.group_exprs.get(c.0).is_some_and(|e| crate::join::collations_agree(st, unique, e.collation)))
        };
        let determines = snapshot
            .indexes_of(table.oid)
            .iter()
            .filter(|i| i.unique && i.valid && i.immediate && i.predicate.is_none() && !i.key_columns().is_empty())
            // `record_image_ops` compares bytes (`*=`), so it tells apart rows that GROUP BY calls equal.
            .filter(|i| {
                i.key_columns().iter().all(|k| index_am::builtin_opclass(k.opclass).is_none_or(|c| c.name != "record_image_ops"))
            })
            .filter_map(|i| {
                let keys: Vec<i16> = i.key_columns().iter().filter_map(|k| k.column).collect();
                let whole = keys.len() == i.key_columns().len()
                    && keys.iter().all(|&n| grouped(n) && (i.nulls_not_distinct || not_null(n)))
                    && i.key_columns().iter().all(|k| k.column.is_some_and(|n| agrees(n, k.collation)));
                whole.then_some(keys)
            })
            .min_by_key(Vec::len);
        if let Some(keys) = determines {
            out.extend(of_table().filter(|c| !keys.contains(&c.2)).map(|c| c.0));
        }
    }
    out.sort_unstable();
    out
}
