//! Inheritance attribute translation and row conversion helpers for [`super`].
use pgarbor_catalog::model::Relation;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind};
use pgarbor_types::cast::{CastPlan, CastStep};
use pgarbor_types::oids;

/// Parent attnum -> member attnum (by column name), `None` for dropped parent columns.
pub fn attribute_map(parent: &Relation, member: &Relation) -> Vec<Option<i16>> {
    parent
        .columns
        .iter()
        .map(|c| if c.dropped { None } else { member.column_by_name(&c.name).map(|m| m.attnum) })
        .collect()
}

/// PG `make_inh_translation_list`: a child that was kept from an earlier look at the catalog
/// (`CatalogEnv::with_kept_members`) can have been altered since it left the parent.
pub(super) fn check_translation(parent: &Relation, member: &Relation) -> Result<()> {
    for column in parent.columns.iter().filter(|c| !c.dropped) {
        let of = |what: &str| format!("{what} \"{}\" of relation \"{}\"", column.name, member.name);
        let Some(own) = member.column_by_name(&column.name) else {
            return Err(PgError::internal(format!("could not find inherited {}", of("attribute"))));
        };
        let differs = if own.type_id != column.type_id {
            "type"
        } else if own.collation != column.collation {
            "collation"
        } else {
            continue;
        };
        let message = format!("{} does not match parent's {differs}", of("attribute"));
        return Err(PgError::new(SqlState::INVALID_COLUMN_DEFINITION, message));
    }
    Ok(())
}

/// Rewrite `Column{levels_up: 0, rt_index: rt, attnum > 0}` through `map` (parent attnum -> member attnum).
pub fn map_columns(e: BoundExpr, rt: u32, map: &[Option<i16>]) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &x.kind
            && c.levels_up == 0 && c.rt_index == rt && c.attnum > 0 {
                let mapped = map.get((c.attnum - 1) as usize).copied().flatten();
                return match mapped {
                    Some(a) => {
                        let mut c2 = *c;
                        c2.attnum = a;
                        Ok(BoundExpr::new(ExprKind::Column(c2), x.ty))
                    }
                    None => Ok(BoundExpr::null(x.ty)),
                };
            }
        Ok(x)
    })
}

/// A table below another in an inheritance tree, as a range entry of its own (PG `AppendRelInfo`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppendRel {
    /// Range entry of the table it was reached from, in the same query level.
    pub parent: u32,
    pub table: Oid,
}

/// The columns of one range entry in terms of a member of its tree.
#[derive(Clone, Debug)]
pub(crate) struct Translation {
    pub(super) from: u32,
    pub(super) to: u32,
    /// Attribute numbers of the member by those of the other table less one.
    pub(super) map: Vec<Option<i16>>,
    /// The conversion of the member's whole row to the row type of the other table, when the two differ (PG
    /// `ConvertRowtypeExpr`): the member may have more columns, or in another order.
    pub(super) row: Option<CastPlan>,
}

/// Whether `c` converts a row to the row type of a table it inherits from: the only implicit conversion
/// between two row types (a cast that names another row type converts by position).
fn is_row_conversion(c: &CastExpr) -> bool {
    c.form == CoercionForm::Implicit && c.plan.to.oid != oids::RECORD && matches!(c.plan.steps.as_slice(), [CastStep::RecordCoerce { .. }])
}

impl Translation {
    /// The first `columns` columns of the entry `from` as those of the entry `to`.
    pub(crate) fn renamed(from: u32, to: u32, columns: i16) -> Translation {
        Translation { from, to, map: (1..=columns).map(Some).collect(), row: None }
    }

    pub(crate) fn entry(&self) -> u32 {
        self.to
    }

    pub(crate) fn apply(&self, e: BoundExpr) -> Result<BoundExpr> {
        e.transform(&mut |mut x: BoundExpr| -> Result<BoundExpr> {
            // A row that a level above converted: convert once, straight to that type (as PG does). Only
            // into such a conversion: any other cast of the row (`::text`) reads the converted row.
            if let (ExprKind::Cast(outer), Some(_)) = (&mut x.kind, &self.row) {
                if let (true, ExprKind::Cast(inner)) = (is_row_conversion(outer), &outer.arg.kind)
                    && matches!(&inner.arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == self.to && c.attnum == 0)
                        && inner.plan.to == outer.plan.from
                    {
                        outer.plan.from = inner.plan.from;
                        outer.arg = inner.arg.clone();
                    }
                return Ok(x);
            }
            let ExprKind::Column(c) = &x.kind else { return Ok(x) };
            if c.levels_up != 0 || c.rt_index != self.from {
                return Ok(x);
            }
            let mut to = *c;
            to.rt_index = self.to;
            if let (0, Some(plan)) = (c.attnum, &self.row) {
                let own = BoundExpr { kind: ExprKind::Column(to), ty: plan.from, ..x };
                let cast = CastExpr { arg: own, plan: plan.clone(), form: CoercionForm::Implicit };
                return Ok(BoundExpr::new(ExprKind::Cast(Box::new(cast)), plan.to));
            }
            if c.attnum > 0 {
                let Some(attnum) = usize::try_from(c.attnum - 1).ok().and_then(|i| self.map.get(i).copied().flatten()) else {
                    return Ok(BoundExpr::null(x.ty));
                };
                to.attnum = attnum;
            }
            Ok(BoundExpr { kind: ExprKind::Column(to), ..x })
        })
    }

    /// `e`, in the terms of the member, in those of the other table. `None` if it reads a column that this does not have.
    pub(crate) fn back(&self, e: BoundExpr) -> Result<Option<BoundExpr>> {
        let mut known = true;
        let e = e.transform(&mut |mut x: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Column(c) = &mut x.kind
                && c.levels_up == 0 && c.rt_index == self.to {
                    c.rt_index = self.from;
                    if c.attnum > 0 {
                        match self.map.iter().position(|a| *a == Some(c.attnum)) {
                            Some(at) => c.attnum = at as i16 + 1,
                            None => known = false,
                        }
                    }
                }
            Ok(x)
        })?;
        Ok(known.then_some(e))
    }

    pub(crate) fn all(&self, exprs: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
        exprs.iter().map(|e| self.apply(e.clone())).collect()
    }

    /// First by `self`, then by `next`.
    pub(crate) fn then(&self, next: &Translation) -> Translation {
        let through = |a: &Option<i16>| a.and_then(|a| next.map.get(usize::try_from(a - 1).ok()?).copied().flatten());
        let row = match (&self.row, &next.row) {
            (Some(up), Some(down)) => Some(CastPlan { from: down.from, ..up.clone() }),
            (up, down) => up.clone().or_else(|| down.clone()),
        };
        Translation { from: self.from, to: next.to, map: self.map.iter().map(through).collect(), row }
    }
}
