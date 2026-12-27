//! Where the executor takes a composite value apart, it first makes sure the value can still be
//! read with the current definition of its type (`pgarbor_types::record_version`).

use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::composite::Stamp;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::datum::Record;
use pgarbor_types::{oids, record_version, Datum, TypeId};

use crate::context::ExecContext;

/// `fields`, one for each live attribute or for every one, as a new value of composite type `type_oid` or of a
/// domain over it. For `record` they are an anonymous row.
pub(crate) fn new_row(cx: &ExecContext, type_oid: Oid, fields: Vec<Datum>) -> Datum {
    Datum::Record(record_version::stamped(&cx.se.env, type_oid, fields))
}

/// `value` as composite type `type_oid` now reads it; anything but a record passes.
pub(crate) fn readable(cx: &ExecContext, type_oid: Oid, value: Datum) -> Result<Datum> {
    let Datum::Record(value) = value else {
        return Ok(value);
    };
    let io = cx.se.io_ctx();
    let read = record_version::readable(io.env, io.config.composite_mismatch, type_oid, &value)?;
    Ok(Datum::Record(match read {
        std::borrow::Cow::Owned(read) => read,
        std::borrow::Cow::Borrowed(_) => value,
    }))
}

/// `value`, which [`readable`] gave for type `type_oid`, as an anonymous row of the live attributes.
pub(crate) fn live_values(cx: &ExecContext, type_oid: Oid, value: Datum) -> Datum {
    let Datum::Record(value) = value else {
        return value;
    };
    let type_oid = record_version::own_type(type_oid, &value);
    let Some(fields) = cx.se.env.composite_fields(type_oid).filter(|fields| fields.iter().any(|f| f.dropped)) else {
        return Datum::record(value.into_fields());
    };
    // Without a stamp, a value with as many fields as there are live attributes has no others.
    if value.stamp().is_none() && value.len() == fields.iter().filter(|f| !f.dropped).count() {
        return Datum::Record(value);
    }
    let dropped = fields.iter().map(|f| f.dropped).chain(std::iter::repeat(false));
    Datum::Record(value.into_iter().zip(dropped).filter(|(_, dropped)| !dropped).map(|(v, _)| v).collect())
}

/// The definition of a composite type that the live fields of a PL/pgSQL variable follow: what a value
/// that leaves the variable needs besides them.
#[derive(Clone, Debug)]
pub(crate) struct RowLayout {
    stamp: Stamp,
    /// Of every attribute.
    dropped: Rc<[bool]>,
}

impl RowLayout {
    /// The layout of a value of composite type `type_oid` made now; `None` for another type.
    pub(crate) fn of_type(cx: &ExecContext, type_oid: Oid) -> Option<RowLayout> {
        let type_oid = pgarbor_types::registry::base_type(&cx.se.env, type_oid);
        let version = cx.se.env.row_version(type_oid, usize::MAX)?.version;
        let fields = cx.se.env.composite_fields(type_oid)?;
        Some(RowLayout { stamp: Stamp::new(type_oid, version)?, dropped: fields.iter().map(|f| f.dropped).collect() })
    }

    /// The layout of `value`, which [`readable`] gave; `None` for an anonymous row.
    pub(crate) fn of_value(cx: &ExecContext, value: &Datum) -> Option<RowLayout> {
        let Datum::Record(value) = value else { return None };
        RowLayout::of_type(cx, value.stamp()?.type_oid())
    }

    /// `live` as a value of the type, with a place for each dropped attribute.
    pub(crate) fn outer_value(&self, live: &Record) -> Datum {
        if live.len() != self.dropped.iter().filter(|dropped| !**dropped).count() {
            return Datum::Record(live.clone());
        }
        let mut values = live.iter().cloned();
        let all = self.dropped.iter().map(|dropped| if *dropped { Datum::Null } else { values.next().unwrap_or(Datum::Null) });
        Datum::Record(Record::with_stamp(all.collect(), Some(self.stamp)))
    }

    pub(crate) fn type_oid(&self) -> Oid {
        self.stamp.type_oid()
    }

    pub(crate) fn stamp(&self) -> Stamp {
        self.stamp
    }

    /// Whether the two have an attribute, or a dropped one, at the same places.
    pub(crate) fn same_places(&self, other: &RowLayout) -> bool {
        self.dropped == other.dropped
    }

    /// Whether the type still has the definition this was made from. A dropped attribute keeps its place and
    /// renews no version.
    pub(crate) fn is_current(&self, cx: &ExecContext) -> bool {
        let type_oid = self.stamp.type_oid();
        let now = cx.se.env.row_version(type_oid, usize::MAX);
        now.is_some_and(|now| now.version == self.stamp.version)
            && cx.se.env.composite_fields(type_oid).is_some_and(|f| f.iter().map(|f| f.dropped).eq(self.dropped.iter().copied()))
    }
}

/// `value`, of type `ty`, for a place where only the value itself says what it holds: an anonymous
/// record that leaves a function. A composite value anywhere in it keeps no place for a dropped
/// attribute, or it would be printed as an empty field.
pub(crate) fn without_dropped(cx: &ExecContext, ty: TypeId, value: Datum) -> Datum {
    let env = &cx.se.env;
    let oid = pgarbor_types::registry::base_type(env, ty.oid);
    let (value, types): (Datum, Vec<TypeId>) = match env.composite_fields(oid) {
        Some(fields) => (live_values(cx, oid, value), fields.iter().filter(|f| !f.dropped).map(|f| f.type_id).collect()),
        None => match pgarbor_types::anon_record::field_types(env, ty) {
            Some(types) => (value, types.to_vec()),
            None => return value,
        },
    };
    match value {
        Datum::Record(values) if values.len() == types.len() => {
            Datum::Record(values.into_iter().zip(types).map(|(v, t)| without_dropped(cx, t, v)).collect())
        }
        value => value,
    }
}

/// A field selected from what a function returns as `record` (OUT parameters) is checked against the
/// value's own row type, which a SQL function's `ROW(..)` can make differ from the declared one.
pub(crate) fn check_returned_field(cx: &ExecContext, record: &pgarbor_types::datum::Record, field: usize, expected: TypeId) -> Result<()> {
    let env = &cx.se.env;
    let Some(typmod) = record.shape() else { return Ok(()) };
    let types = pgarbor_types::anon_record::field_types(env, TypeId::new(pgarbor_types::oids::RECORD, typmod));
    match types.as_deref().and_then(|types| types.get(field)) {
        Some(held) if held.oid != expected.oid && held.oid != pgarbor_types::oids::UNKNOWN => Err(wrong_type(cx, field, held.oid, expected)?),
        _ => Ok(()),
    }
}

fn wrong_type(cx: &ExecContext, field: usize, held: Oid, expected: TypeId) -> Result<PgError> {
    let env = &cx.se.env;
    Ok(PgError::new(SqlState::DATATYPE_MISMATCH, format!("attribute {} has wrong type", field + 1)).with_detail(format!(
        "Table has type {}, but query expects {}.",
        pgarbor_types::names::format_type(env, held, -1)?,
        pgarbor_types::names::format_type(env, expected.oid, -1)?,
    )))
}

/// A field selection was planned with the attribute's type of then (PG `ExecEvalFieldSelect`).
pub(crate) fn check_field_type(cx: &ExecContext, type_oid: Oid, field: usize, expected: TypeId) -> Result<()> {
    let env = &cx.se.env;
    let Some(fields) = env.composite_fields(type_oid) else {
        return Ok(());
    };
    match fields.get(field) {
        Some(f) if !f.dropped && f.type_id.oid != expected.oid => Err(wrong_type(cx, field, f.type_id.oid, expected)?),
        _ => Ok(()),
    }
}

/// An aggregate over `record` gives back one of its inputs, whose type its result no longer names: the values
/// of a composite type that do not say it themselves (from a file without stamps) get their stamp here.
pub(crate) fn name_record_inputs(cx: &ExecContext, inputs: &[BoundExpr], values: &mut [Datum]) -> Result<()> {
    for (input, value) in inputs.iter().zip(values) {
        if let Datum::Record(record) = value {
            if record.stamp().is_none() && input.ty.oid != oids::RECORD {
                let type_oid = pgarbor_types::registry::base_type(&cx.se.env, input.ty.oid);
                let io = cx.se.io_ctx();
                *record = record_version::named(io.env, io.config.composite_mismatch, type_oid, std::mem::replace(record, Record::from(Vec::new())))?;
            }
        }
    }
    Ok(())
}
