//! `tsvector_update_trigger` and `tsvector_update_trigger_column`: BEFORE ROW INSERT/UPDATE
//! triggers that keep a `tsvector` column in step with text columns. PG: `utils/adt/tsvector_op.c`.
//! Trigger arguments: the tsvector column, the configuration (a schema-qualified name, or a
//! `regconfig` column), then the text columns.
use pgarbor_catalog::model::{Trigger, TriggerEvent, TriggerTiming};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::context::RegKind;
use pgarbor_types::scalar::oid_types::name_components;
use pgarbor_types::tsearch::build::{columns_to_tsvector, config_of};
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};

use crate::context::ExecContext;
use crate::tabledesc::TableDesc;

/// Where the text search configuration comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigSource {
    Name,
    Column,
}

impl ConfigSource {
    /// The variant a trigger function oid names, if it is one of these two builtins.
    pub(crate) fn of(function: Oid) -> Option<ConfigSource> {
        match function {
            3752 => Some(ConfigSource::Name),
            3753 => Some(ConfigSource::Column),
            _ => None,
        }
    }
}

fn protocol(message: &str) -> PgError {
    PgError::new(SqlState(*b"XX000"), format!("tsvector_update_trigger: {message}"))
}

/// The slot of the column named by a trigger argument, checked to be usable as `target`.
fn column(
    env: &dyn TypeEnv,
    td: &TableDesc,
    name: &str,
    target: Oid,
    missing: &str,
    mismatch: &str,
) -> Result<usize> {
    let Some((slot, col)) = td.cols.iter().enumerate().find(|(_, c)| !c.dropped && c.name == name) else {
        return Err(PgError::new(SqlState::UNDEFINED_COLUMN, format!("{missing} \"{name}\" does not exist")));
    };
    if !is_binary_coercible(env, col.ty.oid, target)? {
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("column \"{name}\" is {mismatch}")));
    }
    Ok(slot)
}

fn named_config(env: &dyn TypeEnv, name: &str) -> Result<Oid> {
    let parts = name_components(name);
    if parts.iter().any(String::is_empty) {
        return Err(PgError::new(SqlState(*b"42602"), "invalid name syntax"));
    }
    // A schema is required, so that the result does not depend on the search path.
    if parts.len() < 2 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("text search configuration name \"{name}\" must be schema-qualified"),
        ));
    }
    if let Some(found) = env.reg_lookup(RegKind::Config, name)? {
        return Ok(found);
    }
    // The `regconfig` lookup does not tell a missing schema from a missing configuration.
    if let [.., schema, _] = parts.as_slice() {
        let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
        if env.reg_lookup(RegKind::Namespace, &quoted)?.is_none() {
            return Err(PgError::new(SqlState::INVALID_SCHEMA_NAME, format!("schema \"{schema}\" does not exist")));
        }
    }
    Err(PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("text search configuration \"{}\" does not exist", parts.join(".")),
    ))
}

/// The NEW row (live columns only) with the tsvector column rebuilt from the text columns.
pub(crate) fn run(
    cx: &mut ExecContext,
    source: ConfigSource,
    trigger: &Trigger,
    td: &TableDesc,
    event: TriggerEvent,
    new: Option<&[Datum]>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    if !trigger.row {
        return Err(protocol("must be fired for row"));
    }
    if trigger.timing != TriggerTiming::Before {
        return Err(protocol("must be fired BEFORE event"));
    }
    let new = match (event, new) {
        (TriggerEvent::Insert | TriggerEvent::Update, Some(new)) => new,
        _ => return Err(protocol("must be fired for INSERT or UPDATE")),
    };
    let [target, config, columns @ ..] = trigger.args.as_slice() else {
        return Err(too_few_arguments());
    };
    if columns.is_empty() {
        return Err(too_few_arguments());
    }
    // An UPDATE that assigns none of the source columns leaves the vector as it is.
    let mut update_needed = event == TriggerEvent::Insert;
    let value = |slot: usize| new.get(slot).unwrap_or(&Datum::Null);
    let result_type = TypeId::of(oids::TSVECTOR);
    let (target, vector) = crate::eval_call::with_func_ctx(cx, &[], result_type, |ctx| {
        let target = column(ctx.env, td, target, oids::TSVECTOR, "tsvector column", "not of tsvector type")?;
        let config = match source {
            ConfigSource::Name => named_config(ctx.env, config)?,
            ConfigSource::Column => {
                let slot =
                    column(ctx.env, td, config, oids::REGCONFIG, "configuration column", "not of regconfig type")?;
                let datum = value(slot);
                if datum.is_null() {
                    return Err(PgError::new(
                        SqlState::NULL_VALUE_NOT_ALLOWED,
                        format!("configuration column \"{config}\" must not be null"),
                    ));
                }
                datum.as_oid().ok_or_else(|| PgError::internal("regconfig column without an oid"))?
            }
        };
        let config = config_of(ctx, config)?;
        let mut documents = Vec::with_capacity(columns.len());
        for name in columns {
            let slot = column(ctx.env, td, name, oids::TEXT, "column", "not of a character type")?;
            update_needed |= td.cols.get(slot).is_some_and(|c| updated.contains(&c.attnum));
            let datum = value(slot);
            if !datum.is_null() {
                documents.push(datum.as_str().ok_or_else(|| PgError::internal("text column without text"))?);
            }
        }
        Ok((target, columns_to_tsvector(ctx, &config, documents)?))
    })?;
    let mut row = new.to_vec();
    if let Some(slot) = row.get_mut(target).filter(|_| update_needed) {
        *slot = Datum::TsVector(Box::new(vector));
    }
    Ok(Some(td.cols.iter().zip(row).filter(|(col, _)| !col.dropped).map(|(_, v)| v).collect()))
}

fn too_few_arguments() -> PgError {
    // PostgreSQL's message, unbalanced parenthesis included.
    protocol("arguments must be tsvector_field, ts_config, text_field1, ...)")
}
