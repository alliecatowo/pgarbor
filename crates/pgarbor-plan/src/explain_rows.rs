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
    /// MERGE lays its RETURNING input out itself; empty for the other statements.
    merged: Vec<BoundExpr>,
}

impl DmlRows {
    /// The RETURNING input of MERGE: image, old and new row, the input row, the action, the two `tableoid`s
    /// and the system columns of the three rows.
    pub(crate) fn merge_returning(
        &mut self,
        target: &ModifyTarget,
        [target_rt, old_rt, new_rt, action_rt]: [u32; 4],
        input: &[BoundExpr],
        system: &[i16],
    ) {
        let rows = [target_rt, old_rt, new_rt];
        let mut row: Vec<BoundExpr> = rows.iter().flat_map(|&rt| version(target, rt)).collect();
        row.extend(input.iter().cloned());
        row.push(BoundExpr::column(0, action_rt, 1, pgarbor_types::TypeId::TEXT));
        let column = |rt, attnum| BoundExpr::column(0, rt, attnum, pgarbor_types::TypeId::OID);
        row.extend([old_rt, new_rt].map(|rt| column(rt, TABLEOID_ATTNUM)));
        row.extend(rows.iter().flat_map(|&rt| system.iter().map(move |&attnum| column(rt, attnum))));
        self.merged = row;
    }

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
        if !self.merged.is_empty() {
            return self.merged.clone();
        }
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
        // A version of the row that may be absent is still one Var to PG (`transformWholeRowRef`).
        if let Some(var) = unless_absent(&x) {
            return Ok(var);
        }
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

/// The whole row in `CASE WHEN t.tableoid IS NULL THEN NULL ELSE t.* END`, which is how a row that may be absent is
/// read.
fn unless_absent(e: &BoundExpr) -> Option<BoundExpr> {
    let ExprKind::Case(case) = &e.kind else { return None };
    let (None, [arm], Some(row)) = (&case.arg, case.arms.as_slice(), &case.default) else { return None };
    let ExprKind::NullTest(test) = &arm.cond.kind else { return None };
    let (ExprKind::Column(id), ExprKind::Column(var)) = (&test.arg.kind, &row.kind) else { return None };
    let absent = test.is_null && matches!(&arm.result.kind, ExprKind::Const(_));
    (absent && var.attnum == 0 && id.attnum < 0 && id.rt_index == var.rt_index).then(|| (**row).clone())
}

fn version(target: &ModifyTarget, rt: u32) -> Vec<BoundExpr> {
    target.meta.columns.iter().map(|c| BoundExpr::column(0, rt, c.attnum, c.ty)).collect()
}
