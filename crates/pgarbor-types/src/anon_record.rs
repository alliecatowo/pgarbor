//! Static field types of anonymous `record` values.
//!
//! As in PostgreSQL, the typmod of a `record` type identifies the row descriptor, so the field types
//! follow the expression through subqueries, grouping, DISTINCT and set operations. The typmod is a
//! hash of the descriptor: the same shape always gets the same number, and a number that was never
//! registered (or a colliding shape) simply means "field types unknown".
use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, RwLock};

use crate::{oids, TypeId};

/// Distinct shapes remembered per process; later ones stay untyped.
const MAX_SHAPES: usize = 65_536;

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
    let typmod = (hasher.finish() & i32::MAX as u64) as i32;
    let Ok(mut shapes) = SHAPES.write() else { return TypeId::RECORD };
    let full = shapes.len() >= MAX_SHAPES;
    match shapes.entry(typmod) {
        Entry::Occupied(e) if *e.get() != fields => return TypeId::RECORD,
        Entry::Occupied(_) => {}
        Entry::Vacant(_) if full => return TypeId::RECORD,
        Entry::Vacant(e) => {
            e.insert(fields);
        }
    }
    TypeId::new(oids::RECORD, typmod)
}

/// Field types of an anonymous record type, when its shape is known.
pub fn field_types(ty: TypeId) -> Option<Arc<[TypeId]>> {
    if ty.oid != oids::RECORD || ty.typmod < 0 {
        return None;
    }
    SHAPES.read().ok()?.get(&ty.typmod).cloned()
}
