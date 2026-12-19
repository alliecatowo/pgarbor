//! Static field types of anonymous `record` values.
//!
//! As in PostgreSQL, the typmod of a `record` type identifies the row descriptor, so the field types
//! follow the expression through subqueries, grouping, DISTINCT and set operations. The typmod is a
//! hash of the descriptor (next free number on collision), so a shape almost always gets the same
//! number in every process, and a number that was never registered means "field types unknown".
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, RwLock};

use crate::{oids, TypeId};

static SHAPES: LazyLock<RwLock<HashMap<i32, Arc<[TypeId]>>>> = LazyLock::new(Default::default);

/// The `record` type with these field types. Field typmods are dropped (they do not affect
/// comparison), except a nested record's, which names its own descriptor.
pub fn record_type(fields: impl IntoIterator<Item = TypeId>) -> TypeId {
    let fields: Arc<[TypeId]> = fields
        .into_iter()
        .map(|t| match t.oid {
            oids::RECORD => t,
            oids::UNKNOWN => TypeId::TEXT,
            oid => TypeId::new(oid, -1),
        })
        .collect();
    let mut hasher = DefaultHasher::new();
    fields.hash(&mut hasher);
    let start = (hasher.finish() & i32::MAX as u64) as i32;
    match intern(start, fields) {
        Some(typmod) => TypeId::new(oids::RECORD, typmod),
        None => TypeId::RECORD,
    }
}

/// The number of `fields`, looking from `start`. Nearly every call finds it under the read lock.
fn intern(start: i32, fields: Arc<[TypeId]>) -> Option<i32> {
    let mut typmod = start;
    {
        let shapes = SHAPES.read().ok()?;
        while let Some(known) = shapes.get(&typmod) {
            if *known == fields {
                return Some(typmod);
            }
            typmod = typmod.checked_add(1).unwrap_or(0);
        }
    }
    let mut shapes = SHAPES.write().ok()?;
    while *shapes.entry(typmod).or_insert_with(|| fields.clone()) != fields {
        typmod = typmod.checked_add(1).unwrap_or(0);
    }
    Some(typmod)
}

/// Field types of an anonymous record type, when its shape is known.
pub fn field_types(ty: TypeId) -> Option<Arc<[TypeId]>> {
    if ty.oid != oids::RECORD || ty.typmod < 0 {
        return None;
    }
    SHAPES.read().ok()?.get(&ty.typmod).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colliding_shapes_get_distinct_numbers() {
        let a: Arc<[TypeId]> = vec![TypeId::INT4].into();
        let b: Arc<[TypeId]> = vec![TypeId::INT8].into();
        let first = intern(i32::MAX, a.clone());
        let second = intern(i32::MAX, b.clone());
        assert_ne!(first, second);
        assert_eq!((intern(i32::MAX, a), intern(i32::MAX, b)), (first, second));
    }
}
