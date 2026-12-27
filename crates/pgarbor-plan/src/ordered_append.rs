//! The partitions of a table read one after the other give the rows in the order of the partition key, so that order
//! needs no `Merge Append` (PG `generate_orderedappend_paths`, `build_partition_pathkeys`, `partitions_are_ordered` in
//! `src/backend/optimizer/path/allpaths.c`). Ported under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind};

use crate::plan::SortKeySpec;
use crate::wanted::Equal;

/// The order in which the inputs of an append relation follow each other.
#[derive(Debug)]
pub(crate) struct PartitionOrder {
    /// Each column of the partition key with its collation. `None` for one that the query has no expression for.
    pub keys: Vec<(Option<BoundExpr>, Oid)>,
    /// What the conditions of the scan make equal or constant.
    pub equal: std::rc::Rc<Equal>,
}

/// The default collation and no collation are the same here.
fn plain_collation(collation: Oid) -> Oid {
    const DEFAULT: Oid = 100;
    if collation == DEFAULT { 0 } else { collation }
}

impl PartitionOrder {
    /// Whether the inputs, read from the first (`Some(false)`) or from the last (`Some(true)`), give the rows in `order`.
    pub(crate) fn direction(&self, order: &[SortKeySpec]) -> Option<bool> {
        if self.keys.is_empty() {
            return None;
        }
        let order = self.equal.needed(order);
        let descending = order.first()?.descending;
        // NULLs are in the last partition.
        if order.iter().any(|k| k.descending != descending || k.nulls_first != descending || k.using_op.is_some()) {
            return None;
        }
        let mut found = 0;
        for (expr, collation) in &self.keys {
            if expr.as_ref().is_some_and(|e| self.equal.redundant(e, &[])) {
                continue;
            }
            // All of `order` is given by the leading columns of the key.
            let Some(want) = order.get(found) else {
                return (found > 0).then_some(descending);
            };
            let expr = expr.as_ref()?;
            let own = if want.collation != 0 { want.collation } else { want.expr.collation };
            if !want.orders(expr) || plain_collation(own) != plain_collation(*collation) {
                return None;
            }
            found += 1;
        }
        // The whole key is a leading part of `order`: each input sorts the rest.
        (found > 0).then_some(descending)
    }
}

/// The column `attnum` of range entry `rt` among the expressions `known`, which may contain it.
pub(crate) fn column_of<'e>(known: impl IntoIterator<Item = &'e BoundExpr>, rt: u32, attnum: i16) -> Option<BoundExpr> {
    let is_it = |e: &BoundExpr| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum);
    for root in known {
        let mut found = None;
        root.any(&mut |e| {
            if is_it(e) {
                found = Some(e.clone());
            }
            found.is_some()
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_types::TypeId;
    use std::rc::Rc;

    fn key(expr: BoundExpr, descending: bool, nulls_first: bool, collation: Oid) -> SortKeySpec {
        SortKeySpec { expr, descending, nulls_first, collation, using_op: None }
    }

    #[test]
    fn direction_matches_leading_partition_keys_and_collation() {
        let a = BoundExpr::column(0, 1, 1, TypeId::TEXT).collated(100);
        let b = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let po = PartitionOrder {
            keys: vec![(Some(a.clone()), 0), (Some(b.clone()), 0)],
            equal: Rc::new(Equal::default()),
        };
        assert_eq!(po.direction(&[key(a.clone(), false, false, 100)]), Some(false));
        assert_eq!(po.direction(&[key(a.clone(), true, true, 0)]), Some(true));
        assert_eq!(po.direction(&[key(a.clone(), false, true, 0)]), None);
        assert_eq!(po.direction(&[key(a.clone(), false, false, 950)]), None);
        assert_eq!(po.direction(&[key(a, false, false, 0), key(b, false, false, 0)]), Some(false));
    }

    #[test]
    fn empty_partition_keys_never_claim_order() {
        let a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let po = PartitionOrder { keys: Vec::new(), equal: Rc::new(Equal::default()) };
        assert_eq!(po.direction(&[key(a, false, false, 0)]), None);
    }
}
