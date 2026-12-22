//! Matching a row a function returned to the row type it must have (PG `convert_tuples_by_position`):
//! the columns are paired by position and must have exactly the expected types. Nothing is cast.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{anon_record, Datum, TypeId};

use super::state;
use crate::context::ExecContext;
use crate::plfunc;

/// What is known about the columns of a row value.
pub(super) struct RowColumns {
    /// `None` when the row type was never described.
    types: Option<Vec<TypeId>>,
    /// The types carry their type modifiers. An anonymous ROW shape drops them, so a missing
    /// modifier there means "not known", not "none".
    exact: bool,
}

impl RowColumns {
    /// The columns of a row of type `ty`. `var_fields` are the columns recorded for the variable
    /// the row was read from; they keep the modifiers an anonymous shape lost.
    pub(super) fn of(cx: &ExecContext, ty: TypeId, var_fields: Option<&[(String, TypeId)]>) -> RowColumns {
        let env = &cx.se.env;
        let named = plfunc::composite_fields(cx, ty.oid).or_else(|| env.record_shapes().named_fields(ty));
        if let Some(fields) = named {
            return RowColumns { types: Some(fields.into_iter().map(|(_, t)| t).collect()), exact: true };
        }
        let types = anon_record::field_types(env, ty).map(|shape| {
            let known = var_fields.filter(|f| f.len() == shape.len());
            shape
                .iter()
                .enumerate()
                .map(|(k, t)| match known {
                    Some(f) if f[k].1.oid == t.oid => f[k].1,
                    _ => *t,
                })
                .collect()
        });
        RowColumns { types, exact: false }
    }
}

/// `values` as a row of the columns `want`; 42804 `mismatch` when a column's type or the number of
/// columns differs, the first wrong type before the count.
pub(super) fn convert_by_position(
    cx: &mut ExecContext,
    values: Vec<Datum>,
    got: &RowColumns,
    want: &[(String, TypeId)],
    mismatch: &str,
) -> Result<Vec<Datum>> {
    let error = |detail: String| PgError::new(SqlState::DATATYPE_MISMATCH, mismatch).with_detail(detail);
    if let Some(types) = &got.types {
        for (i, (have, (name, need))) in types.iter().zip(want).enumerate() {
            let typmod_differs = need.typmod >= 0 && have.typmod != need.typmod && (got.exact || have.typmod >= 0);
            if have.oid != need.oid || typmod_differs {
                let type_name = |t: &TypeId| pgarbor_types::names::format_type(&cx.se.env, t.oid, t.typmod);
                return Err(error(format!(
                    "Returned type {} does not match expected type {} in column \"{name}\" (position {}).",
                    type_name(have)?,
                    type_name(need)?,
                    i + 1
                )));
            }
        }
    }
    let count = got.types.as_ref().map_or(values.len(), Vec::len);
    if count != want.len() || values.len() != want.len() {
        return Err(error(format!(
            "Number of returned columns ({count}) does not match expected column count ({}).",
            want.len()
        )));
    }
    if got.exact {
        return Ok(values);
    }
    // A value whose type or modifier is not known is held to the column's by assignment.
    values
        .into_iter()
        .zip(want)
        .enumerate()
        .map(|(k, (value, (_, need)))| {
            let from = match &got.types {
                Some(types) => types[k],
                None => TypeId::of(state::datum_type(&value)),
            };
            plfunc::coerce_value(cx, value, from, *need)
        })
        .collect()
}
