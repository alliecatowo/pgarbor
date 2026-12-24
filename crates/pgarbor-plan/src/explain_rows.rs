//! The rows that the expressions of a data-modifying node read by position, as terms EXPLAIN can write. The executor
//! lays them out as `build_dml` says.
use pgarbor_sql::ir::{BoundExpr, ExprKind};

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

/// `e` with the row constructors that stand for a whole row of one of the `columns` wide versions of the target named
/// as that row again: PG prints `t.*`.
pub(crate) fn name_whole_rows(e: BoundExpr, columns: usize) -> BoundExpr {
    let whole = e.clone().transform(&mut |x: BoundExpr| {
        let ExprKind::Row(row) = &x.kind else { return Ok(x) };
        if row.explicit_cast || x.ty.oid == pgarbor_types::oids::RECORD || row.args.len() != columns {
            return Ok(x);
        }
        let column = |a: &BoundExpr| match &a.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 => Some((c.rt_index, c.attnum)),
            _ => None,
        };
        let Some(read) = row.args.iter().map(column).collect::<Option<Vec<_>>>() else { return Ok(x) };
        let in_order = read.windows(2).all(|w| w[0].0 == w[1].0 && w[0].1 < w[1].1);
        Ok(match read.first() {
            Some((rt, _)) if in_order => BoundExpr::column(0, *rt, 0, x.ty),
            _ => x,
        })
    });
    whole.unwrap_or(e)
}

fn version(target: &ModifyTarget, rt: u32) -> Vec<BoundExpr> {
    target.meta.columns.iter().map(|c| BoundExpr::column(0, rt, c.attnum, c.ty)).collect()
}
