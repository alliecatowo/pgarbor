//! Targetlist and group-clause generation helpers for set operations (split from `prepunion.rs`).

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, CastExpr, CoercionForm, ExprKind};
use pgarbor_types::cast::{CastContext, CastPlan, CastStep};
use pgarbor_types::TypeId;

use super::{SetOpTargetEntry, SetOperationStmt, SortGroupClause};

/// PG `generate_setop_tlist`.
///
/// Generate the targetlist for a set-operation plan node, copying constants when `hack_constants` is set
/// and applying implicit coercions / collation relabels when types or collations differ.
pub(super) fn generate_setop_tlist(
    col_types: &[TypeId],
    col_collations: &[Oid],
    varno: u32,
    hack_constants: bool,
    input_tlist: &[SetOpTargetEntry],
    refnames_tlist: &[SetOpTargetEntry],
    coerce_expr: Option<&dyn Fn(BoundExpr, TypeId) -> Result<BoundExpr>>,
) -> Result<(Vec<SetOpTargetEntry>, bool)> {
    let live_in: Vec<&SetOpTargetEntry> = input_tlist.iter().filter(|t| !t.resjunk).collect();
    let live_ref: Vec<&SetOpTargetEntry> = refnames_tlist.iter().filter(|t| !t.resjunk).collect();
    if live_in.len() != col_types.len() || live_ref.len() != col_types.len() || col_collations.len() != col_types.len() {
        return Err(PgError::internal("set operation targetlist arity mismatch"));
    }

    let mut tlist = Vec::with_capacity(col_types.len());
    let mut trivial_tlist = true;

    for (idx, (((&col_type, &col_coll), input_tle), ref_tle)) in col_types
        .iter()
        .zip(col_collations)
        .zip(&live_in)
        .zip(&live_ref)
        .enumerate()
    {
        let resno = (idx + 1) as i16;
        let mut expr = if hack_constants && matches!(input_tle.expr.kind, ExprKind::Const(_)) {
            input_tle.expr.clone()
        } else {
            BoundExpr::column(0, varno, input_tle.resno, input_tle.expr.ty).collated(input_tle.expr.collation)
        };

        if expr.ty.oid != col_type.oid {
            expr = if let Some(coerce) = coerce_expr {
                coerce(expr, col_type)?
            } else {
                let plan = CastPlan {
                    from: expr.ty,
                    to: col_type,
                    context: CastContext::Implicit,
                    steps: vec![CastStep::Relabel],
                };
                BoundExpr::new(
                    ExprKind::Cast(Box::new(CastExpr { arg: expr, plan, form: CoercionForm::Implicit })),
                    col_type,
                )
            };
            trivial_tlist = false;
        }

        if expr.collation != col_coll {
            let ty = expr.ty;
            let plan = CastPlan {
                from: ty,
                to: ty,
                context: CastContext::Implicit,
                steps: vec![CastStep::Relabel],
            };
            expr = BoundExpr::new(
                ExprKind::Cast(Box::new(CastExpr { arg: expr, plan, form: CoercionForm::Implicit })),
                ty,
            )
            .collated(col_coll);
            trivial_tlist = false;
        }

        tlist.push(SetOpTargetEntry {
            expr,
            resno,
            resname: ref_tle.resname.clone(),
            ressortgroupref: resno as u32,
            resjunk: false,
        });
    }

    Ok((tlist, trivial_tlist))
}

/// PG `generate_append_tlist`.
///
/// Generate the `varno = 0` targetlist for a set-operation Append node, reconciling typmods across inputs.
pub(super) fn generate_append_tlist(
    col_types: &[TypeId],
    col_collations: &[Oid],
    input_tlists: &[&[SetOpTargetEntry]],
    refnames_tlist: &[SetOpTargetEntry],
) -> Result<Vec<SetOpTargetEntry>> {
    let live_ref: Vec<&SetOpTargetEntry> = refnames_tlist.iter().filter(|t| !t.resjunk).collect();
    if live_ref.len() != col_types.len() || col_collations.len() != col_types.len() {
        return Err(PgError::internal("append targetlist arity mismatch"));
    }

    let mut col_typmods = vec![-1i32; col_types.len()];
    for (list_idx, subtlist) in input_tlists.iter().enumerate() {
        let live_sub: Vec<&SetOpTargetEntry> = subtlist.iter().filter(|t| !t.resjunk).collect();
        if live_sub.len() != col_types.len() {
            return Err(PgError::internal("append input targetlist arity mismatch"));
        }
        for (col_idx, (subtle, &col_type)) in live_sub.iter().zip(col_types).enumerate() {
            if subtle.expr.ty.oid == col_type.oid {
                let subtypmod = subtle.expr.ty.typmod;
                if list_idx == 0 {
                    col_typmods[col_idx] = subtypmod;
                } else if subtypmod != col_typmods[col_idx] {
                    col_typmods[col_idx] = -1;
                }
            } else {
                col_typmods[col_idx] = -1;
            }
        }
    }

    let mut tlist = Vec::with_capacity(col_types.len());
    for (idx, (((&col_type, &col_typmod), &col_coll), ref_tle)) in col_types
        .iter()
        .zip(&col_typmods)
        .zip(col_collations)
        .zip(&live_ref)
        .enumerate()
    {
        let resno = (idx + 1) as i16;
        let ty = TypeId { oid: col_type.oid, typmod: col_typmod };
        let expr = BoundExpr::column(0, 0, resno, ty).collated(col_coll);
        tlist.push(SetOpTargetEntry {
            expr,
            resno,
            resname: ref_tle.resname.clone(),
            ressortgroupref: resno as u32,
            resjunk: false,
        });
    }

    Ok(tlist)
}

/// PG `generate_setop_grouplist`.
///
/// Copy `op.group_clauses` and assign each clause's `tle_sort_group_ref` from the corresponding
/// targetlist entry.
pub(super) fn generate_setop_grouplist(op: &SetOperationStmt, targetlist: &[SetOpTargetEntry]) -> Result<Vec<SortGroupClause>> {
    let mut grouplist = op.group_clauses.clone();
    if grouplist.len() != targetlist.len() {
        return Err(PgError::internal("setop groupClauses length mismatch"));
    }
    for (sgc, tle) in grouplist.iter_mut().zip(targetlist) {
        if tle.resjunk || tle.ressortgroupref != tle.resno as u32 || sgc.tle_sort_group_ref != 0 {
            return Err(PgError::internal("invalid setop targetlist or groupClause"));
        }
        sgc.tle_sort_group_ref = tle.ressortgroupref;
    }
    Ok(grouplist)
}
