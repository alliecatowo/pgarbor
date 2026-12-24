//! How the rows that refer to a referenced key are found (PG `ri_GenerateQual`).
//!
//! PG compares `$key = fkcol` through an equality operator of the referenced index's operator
//! family. Where the family has an operator for the two column types, the key can be looked up in
//! the referencing columns' own types. Otherwise the operator takes the referenced type on both
//! sides and the referencing COLUMN is cast to it. The key is never cast to the column's type: the
//! implicit cast may exist in one direction only, or map several column values to one key.

use crate::runtime::Executor;
use pgarbor_common::Result;
use pgarbor_types::cast::CastContext;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::datum::{Datum, TypeId};
use pgarbor_types::{oids, registry};

/// A referenced key in the form the referencing rows are compared with.
pub(crate) struct Probe {
    pub key: Vec<Datum>,
    /// The types every referencing column is cast to before it is compared with `key`; `None` when
    /// `key` is in the referencing columns' own types, which an index on them can look up.
    pub cast_to: Option<Vec<TypeId>>,
}

/// Whether some referencing column must be cast to be compared with the referenced key.
pub(crate) fn needs_column_cast(env: &dyn TypeEnv, ref_types: &[TypeId], fk_types: &[TypeId]) -> bool {
    // The builtin operator families with operators across their types.
    let family = |oid| match registry::base_type(env, oid) {
        oids::INT2 | oids::INT4 | oids::INT8 => oids::INT8,
        oids::FLOAT4 | oids::FLOAT8 => oids::FLOAT8,
        oids::DATE | oids::TIMESTAMP | oids::TIMESTAMPTZ => oids::TIMESTAMPTZ,
        oids::TEXT | oids::VARCHAR | oids::NAME => oids::TEXT,
        base => base,
    };
    ref_types.iter().zip(fk_types).any(|(referenced, referencing)| family(referenced.oid) != family(referencing.oid))
}

/// Whether the key columns `values` of a referencing row, of types `fk_types` and cast to `cast_to`,
/// equal `key` (a NULL never does).
pub(crate) fn cast_column_matches(
    ex: &mut Executor,
    values: &[(Datum, u32)],
    fk_types: &[TypeId],
    cast_to: &[TypeId],
    key: &[Datum],
) -> Result<bool> {
    for (((value, collation), (from, to)), key) in values.iter().zip(fk_types.iter().zip(cast_to)).zip(key) {
        // A cast function that is not strict is called for NULL too.
        let value = crate::eval_cast::cast_value(ex.cx, value.clone(), *from, *to, CastContext::Implicit)?;
        if !crate::fk::eq_under(&ex.cx.se.env, *collation, *to, &value, key)? {
            return Ok(false);
        }
    }
    Ok(true)
}
