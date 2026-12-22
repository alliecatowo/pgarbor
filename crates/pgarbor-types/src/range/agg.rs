//! `range_agg` and `range_intersect_agg` over ranges and multiranges.
use super::{make_multirange, Range, Subtype};
use crate::agg::{AggSpec, AggState};
use crate::catalog_data::BuiltinAggregate;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum};
use pgarbor_common::{PgError, Result};

/// State for a range aggregate, or `None` when `agg` is not one.
pub(crate) fn make(agg: &BuiltinAggregate, spec: &AggSpec) -> Option<Box<dyn AggState>> {
    match agg.transfn {
        "range_agg_transfn" | "multirange_agg_transfn" => {
            Some(Box::new(RangeAgg { result: spec.result_type.oid, ranges: None }))
        }
        "range_intersect_agg_transfn" | "multirange_intersect_agg_transfn" => {
            Some(Box::new(IntersectAgg { current: None }))
        }
        _ => None,
    }
}

fn only_arg(args: &[Datum]) -> Result<&Datum> {
    args.first().ok_or_else(|| PgError::internal("range aggregate called without an argument"))
}

/// Union of every non-NULL input as one multirange; NULL when there was none.
struct RangeAgg {
    result: pgarbor_common::Oid,
    ranges: Option<Vec<Range>>,
}

impl AggState for RangeAgg {
    fn transition(&mut self, args: &[Datum], _ctx: &FuncCtx) -> Result<()> {
        match only_arg(args)? {
            Datum::Null => {}
            Datum::Range(r) => self.ranges.get_or_insert_default().push((**r).clone()),
            Datum::Multirange(m) => self.ranges.get_or_insert_default().extend(m.ranges.iter().cloned()),
            other => return Err(type_mismatch("range", other)),
        }
        Ok(())
    }

    fn finalize(&self, ctx: &FuncCtx) -> Result<Datum> {
        match &self.ranges {
            None => Ok(Datum::Null),
            Some(ranges) => {
                Ok(Datum::Multirange(Box::new(make_multirange(ctx.env, self.result, ranges.clone())?)))
            }
        }
    }
}

/// Intersection of every non-NULL input; NULL when there was none.
struct IntersectAgg {
    current: Option<Datum>,
}

impl AggState for IntersectAgg {
    fn transition(&mut self, args: &[Datum], ctx: &FuncCtx) -> Result<()> {
        let value = only_arg(args)?;
        if value.is_null() {
            return Ok(());
        }
        self.current = Some(match (&self.current, value) {
            (None, v) => v.clone(),
            (Some(Datum::Range(a)), Datum::Range(b)) => {
                Datum::Range(Box::new(Subtype::of_range(ctx.env, a.type_oid)?.intersect(a, b)?))
            }
            (Some(Datum::Multirange(a)), Datum::Multirange(b)) => {
                Datum::Multirange(Box::new(super::funcs::intersect_multiranges(ctx.env, a, b)?))
            }
            (_, other) => return Err(type_mismatch("range", other)),
        });
        Ok(())
    }

    fn finalize(&self, _ctx: &FuncCtx) -> Result<Datum> {
        Ok(self.current.clone().unwrap_or(Datum::Null))
    }
}
