//! Index scans of system catalogs: the rows the catalog shows that pass the index conditions, in the
//! order of the index. Rows with equal keys stay in the order of a sequential scan, or its reverse when
//! the scan goes backwards.

use std::cmp::Ordering;

use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{IndexScan, KeyEq, ScanDirection};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::compare::cmp_sort;
use pgarbor_types::text::collate::with_collation;

use crate::eval::eval_qual;
use crate::runtime::{Executor, Row};

pub(crate) struct CatalogIndex {
    conditions: Vec<BoundExpr>,
    index: pgarbor_common::Oid,
    backward: bool,
}

/// The equalities of the leading key columns, which the producer of the rows may look up directly.
pub(crate) fn equalities(n: &IndexScan) -> Vec<(i16, BoundExpr)> {
    let eq = n.bounds.eq.iter().zip(&n.index.keys);
    eq.filter_map(|(bound, key)| match (bound, key.column) {
        (KeyEq::Value(value), Some(attnum)) if value.ty.oid == key.ty.oid => Some((attnum, value.clone())),
        _ => None,
    })
    .collect()
}

impl CatalogIndex {
    pub(crate) fn new(n: &IndexScan) -> CatalogIndex {
        CatalogIndex { conditions: n.index_cond.clone(), index: n.index.oid, backward: n.direction == ScanDirection::Backward }
    }

    pub(crate) fn apply(&self, ex: &mut Executor, rows: &mut Vec<Row>) -> Result<()> {
        let index = pgarbor_catalog::system_objects::index(self.index)
            .ok_or_else(|| PgError::internal(format!("system index {} is not listed", self.index)))?;
        let mut kept = Vec::new();
        'rows: for row in rows.drain(..) {
            ex.check_interrupts()?;
            for condition in &self.conditions {
                if !eval_qual(ex, condition, &row)? {
                    continue 'rows;
                }
            }
            kept.push(row);
        }
        if self.backward {
            kept.reverse();
        }
        let mut failed = None;
        kept.sort_by(|a, b| {
            for key in index.key_columns() {
                let Some(at) = key.column.and_then(|c| usize::try_from(c - 1).ok()) else { continue };
                let (Some(x), Some(y)) = (a.get(at), b.get(at)) else { continue };
                let ordering = with_collation(&ex.se().env, key.collation, |env| cmp_sort(env, key.type_id, x, y, false, false));
                match ordering {
                    Ok(Ordering::Equal) => {}
                    Ok(o) if self.backward => return o.reverse(),
                    Ok(o) => return o,
                    Err(e) => {
                        failed.get_or_insert(e);
                        return Ordering::Equal;
                    }
                }
            }
            Ordering::Equal
        });
        *rows = kept;
        failed.map_or(Ok(()), Err)
    }
}
