//! Static field types of anonymous `record` values.
//!
//! A typmod identifies an interned descriptor within this process. IDs are never recycled because
//! a prepared expression can retain a typmod without retaining the descriptor itself.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use pgarbor_common::{PgError, Result, SqlState};

use crate::{oids, TypeId};

// Count both descriptors and fields so wide rows cannot bypass the memory bound.
const MAX_SHAPE_ENTRIES: usize = 1 << 20;

#[derive(Default)]
struct Shapes {
    ids: HashMap<Arc<[TypeId]>, i32>,
    fields: Vec<Arc<[TypeId]>>,
    entries: usize,
}

static SHAPES: LazyLock<RwLock<Shapes>> = LazyLock::new(Default::default);

/// Intern resolved field types. Field typmods do not affect comparison, except the typmod of a
/// nested record, which identifies its descriptor.
pub fn record_type(fields: impl IntoIterator<Item = TypeId>) -> Result<TypeId> {
    let fields: Arc<[TypeId]> = fields
        .into_iter()
        .map(|ty| if ty.oid == oids::RECORD { ty } else { TypeId::of(ty.oid) })
        .collect();
    if fields.iter().any(|ty| ty.oid == oids::UNKNOWN) {
        return Ok(TypeId::RECORD);
    }
    let mut shapes = SHAPES.write().map_err(|_| PgError::internal("record descriptor registry is poisoned"))?;
    let typmod = shapes.intern(fields)?;
    Ok(TypeId::new(oids::RECORD, typmod))
}

impl Shapes {
    fn intern(&mut self, fields: Arc<[TypeId]>) -> Result<i32> {
        // Only already registered descriptors may be nested. Otherwise an unrecognized
        // typmod could become a forward reference or a cycle after another insertion.
        if fields.iter().any(|ty| {
            ty.oid == oids::RECORD && ty.typmod >= 0 && ty.typmod as usize >= self.fields.len()
        }) {
            return Err(PgError::unimplemented("TYP-50", "using an unknown nested record descriptor"));
        }
        if let Some(&typmod) = self.ids.get(&fields) {
            return Ok(typmod);
        }
        let remaining = MAX_SHAPE_ENTRIES - self.entries;
        if fields.len() >= remaining {
            return Err(PgError::unimplemented("TYP-50", "registering more anonymous record descriptors"));
        }
        let typmod = self.fields.len() as i32;
        self.entries += fields.len() + 1;
        self.ids.insert(fields.clone(), typmod);
        self.fields.push(fields);
        Ok(typmod)
    }
}

/// Field types of an anonymous record type, when its shape is known.
pub fn field_types(ty: TypeId) -> Option<Arc<[TypeId]>> {
    if ty.oid != oids::RECORD || ty.typmod < 0 {
        return None;
    }
    SHAPES.read().ok()?.fields.get(ty.typmod as usize).cloned()
}

pub(crate) fn field_count_mismatch() -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, "record value does not match its column count")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_reuses_exact_descriptors_and_preserves_nested_shapes() {
        let narrow = record_type([TypeId::INT4]).unwrap();
        let wide = record_type([TypeId::INT8]).unwrap();
        assert_ne!(narrow, wide);
        assert_eq!(narrow, record_type([TypeId::INT4]).unwrap());
        let nested = record_type([wide]).unwrap();
        assert_eq!(field_types(nested).as_deref(), Some([wide].as_slice()));
    }

    #[test]
    fn registry_rejects_forward_references() {
        let mut shapes = Shapes::default();
        assert!(shapes.intern(vec![TypeId::new(oids::RECORD, 0)].into()).is_err());
        assert_eq!(shapes.intern(vec![TypeId::INT4].into()).unwrap(), 0);
    }

    #[test]
    fn full_registry_keeps_existing_ids() {
        let mut shapes = Shapes { entries: MAX_SHAPE_ENTRIES - 2, ..Shapes::default() };
        let fields: Arc<[TypeId]> = vec![TypeId::INT4].into();
        let typmod = shapes.intern(fields.clone()).unwrap();
        assert!(shapes.intern(vec![TypeId::INT8].into()).is_err());
        assert_eq!(shapes.intern(fields).unwrap(), typmod);
    }
}
