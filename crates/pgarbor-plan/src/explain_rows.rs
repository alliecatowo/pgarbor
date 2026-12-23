//! The rows that the expressions of a data-modifying node read by position, as terms EXPLAIN can write. The executor
//! lays them out as `build_dml` says.
use pgarbor_sql::ir::BoundExpr;

use crate::build_dml::TABLEOID_ATTNUM;
use crate::plan::ModifyTarget;

#[derive(Clone, Debug, Default)]
pub(crate) struct DmlRows {
    /// Range table index of `excluded`.
    pub excluded_rt: u32,
    target_rt: u32,
    old_rt: u32,
    new_rt: u32,
    /// The columns of the FROM items that follow the target's row.
    from: Vec<BoundExpr>,
    system: Vec<i16>,
}

impl DmlRows {
    pub(crate) fn returning(&mut self, target_rt: u32, old_rt: u32, new_rt: u32, from: Vec<BoundExpr>, system: &[i16]) {
        (self.target_rt, self.old_rt, self.new_rt) = (target_rt, old_rt, new_rt);
        self.from = from;
        self.system = system.to_vec();
    }

    /// The row ON CONFLICT DO UPDATE reads: the existing row, then the proposed one.
    pub(crate) fn conflict_row(&self, target: &ModifyTarget) -> Vec<BoundExpr> {
        let mut row = version(target, 1);
        row.extend(version(target, self.excluded_rt));
        row
    }

    /// The row that is written, which the check options read.
    pub(crate) fn new_row(&self, target: &ModifyTarget) -> Vec<BoundExpr> {
        version(target, self.target_rt.max(1))
    }

    /// The row RETURNING reads.
    pub(crate) fn returning_row(&self, target: &ModifyTarget) -> Vec<BoundExpr> {
        let mut row = version(target, self.target_rt);
        row.extend(self.from.iter().cloned());
        for rt in [self.target_rt, self.old_rt, self.new_rt] {
            if rt != self.target_rt {
                row.extend(version(target, rt));
            }
            let system = std::iter::once(TABLEOID_ATTNUM).chain(self.system.iter().copied());
            row.extend(system.map(|attnum| BoundExpr::column(0, rt, attnum, pgarbor_types::TypeId::OID)));
        }
        row
    }
}

fn version(target: &ModifyTarget, rt: u32) -> Vec<BoundExpr> {
    target.meta.columns.iter().map(|c| BoundExpr::column(0, rt, c.attnum, c.ty)).collect()
}
