//! The builtin C triggers `tsvector_update_trigger` and `tsvector_update_trigger_column`, which keep
//! a `tsvector` column in step with text columns. PG: `utils/adt/tsvector_op.c`.
use pgarbor_catalog::model::{Trigger, TriggerEvent, TriggerTiming};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::context::RegKind;
use pgarbor_types::tsearch::build;
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::tabledesc::TableDesc;

/// Where the text search configuration comes from.
#[derive(Clone, Copy)]
pub(crate) enum Variant {
    /// The second argument names it.
    Named,
    /// The second argument names a `regconfig` column of the row.
    Column,
}

impl Variant {
    pub(crate) fn of(function: Oid) -> Option<Variant> {
        match function {
            3752 => Some(Variant::Named),
            3753 => Some(Variant::Column),
            _ => None,
        }
    }
}

/// The NEW image (live columns) with the `tsvector` column recomputed from the text columns. An
/// UPDATE that assigns none of the text columns leaves the row alone.
pub(crate) fn update(
    cx: &mut ExecContext,
    variant: Variant,
    trigger: &Trigger,
    td: &TableDesc,
    event: TriggerEvent,
    new: Option<&[Datum]>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    let protocol = |msg: &str| PgError::internal(format!("tsvector_update_trigger: {msg}"));
    if !trigger.row {
        return Err(protocol("must be fired for row"));
    }
    if trigger.timing != TriggerTiming::Before {
        return Err(protocol("must be fired BEFORE event"));
    }
    let mut update_needed = match event {
        TriggerEvent::Insert => true,
        TriggerEvent::Update => false,
        _ => return Err(protocol("must be fired for INSERT or UPDATE")),
    };
    let Some(new) = new else { return Err(protocol("must be fired for INSERT or UPDATE")) };
    let [target, source, text_columns @ ..] = trigger.args.as_slice() else {
        return Err(protocol("arguments must be tsvector_field, ts_config, text_field1, ...)"));
    };
    if text_columns.is_empty() {
        return Err(protocol("arguments must be tsvector_field, ts_config, text_field1, ...)"));
    }

    // Slot of a column in the row, with its attribute number and type.
    let column = |name: &str, what: &str| -> Result<(usize, i16, TypeId)> {
        td.cols
            .iter()
            .enumerate()
            .find(|(_, c)| !c.dropped && c.name == name)
            .map(|(slot, c)| (slot, c.attnum, c.ty))
            .ok_or_else(|| {
                PgError::new(SqlState::UNDEFINED_COLUMN, format!("{what}column \"{name}\" does not exist"))
            })
    };
    let require = |cx: &ExecContext, name: &str, ty: TypeId, wanted: Oid, kind: &str| -> Result<()> {
        if is_binary_coercible(&cx.se.env, ty.oid, wanted)? {
            Ok(())
        } else {
            Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("column \"{name}\" is not of {kind} type")))
        }
    };
    let value = |slot: usize| new.get(slot).ok_or_else(|| PgError::internal("trigger row is too short"));

    let (target_slot, _, target_type) = column(target, "tsvector ")?;
    require(cx, target, target_type, oids::TSVECTOR, "tsvector")?;

    let config = match variant {
        Variant::Column => {
            let (slot, _, ty) = column(source, "configuration ")?;
            require(cx, source, ty, oids::REGCONFIG, "regconfig")?;
            let datum = value(slot)?;
            if datum.is_null() {
                return Err(PgError::new(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    format!("configuration column \"{source}\" must not be null"),
                ));
            }
            datum.as_oid().ok_or_else(|| PgError::internal("regconfig value is not an oid"))?
        }
        Variant::Named => {
            let parts = pgarbor_catalog::typeenv::split_qualified(source)
                .ok_or_else(|| PgError::new(SqlState(*b"42602"), "invalid name syntax"))?;
            // A schema is required so that the result does not depend on search_path.
            if parts.len() < 2 {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("text search configuration name \"{source}\" must be schema-qualified"),
                ));
            }
            cx.se.env.reg_lookup_impl(RegKind::Config, source)?.ok_or_else(|| {
                PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("text search configuration \"{source}\" does not exist"),
                )
            })?
        }
    };

    let mut documents = Vec::with_capacity(text_columns.len());
    for name in text_columns {
        let (slot, attnum, ty) = column(name, "")?;
        update_needed |= updated.contains(&attnum);
        require(cx, name, ty, oids::TEXT, "a character")?;
        let datum = value(slot)?;
        if !datum.is_null() {
            documents.push(datum.as_str().ok_or_else(|| PgError::internal("text value is not a string"))?);
        }
    }

    let mut row: Vec<Datum> =
        td.cols.iter().zip(new).filter(|(c, _)| !c.dropped).map(|(_, v)| v.clone()).collect();
    if update_needed {
        let vector = crate::eval_call::with_func_ctx(cx, &[], TypeId::of(oids::TSVECTOR), |ctx| {
            let config = build::config_of(ctx, config)?;
            // Unlike `to_tsvector` over a document, positions run on from column to column.
            let (mut position, mut found) = (0, Vec::new());
            for document in documents {
                build::words(ctx, &config, document, &mut position, &mut found)?;
            }
            build::from_words(found)
        })?;
        let live_slot = td.cols.iter().take(target_slot).filter(|c| !c.dropped).count();
        if let Some(slot) = row.get_mut(live_slot) {
            *slot = Datum::TsVector(Box::new(vector));
        }
    }
    Ok(Some(row))
}
