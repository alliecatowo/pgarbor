//! Static field types of anonymous `record` values, used only to build grouping and deduplication
//! keys (`keycodec`). Comparison operators do not read them.
//!
//! A typmod names a descriptor interned in a [`RecordShapes`] registry, one per session as in PG
//! (`TypeEnv::record_shapes`). IDs are never recycled while the registry lives, because a prepared
//! expression can retain a typmod without retaining the descriptor itself. They are unique across
//! registries, so a typmod looked up in the wrong one is unknown rather than another shape.
use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, PoisonError, RwLock, RwLockReadGuard};

use pgarbor_common::{PgError, Result, SqlState};

use crate::context::{CompositeField, TypeEnv};
use crate::{oids, TypeId};

// Count both descriptors and fields so wide rows cannot bypass the memory bound.
const MAX_SHAPE_ENTRIES: usize = 1 << 20;

/// Typmod of a row whose shape found no room. Binding such a row still works, while anything that
/// needs its column types fails ([`check_shape`]) instead of comparing it some other way.
const OVERFLOW_TYPMOD: i32 = i32::MAX;

static NEXT_TYPMOD: AtomicI32 = AtomicI32::new(0);

/// What is true anywhere inside a shape is settled when it is interned: a nested shape can be shared
/// by many columns, so walking it as a tree takes exponential time.
#[derive(Debug, Clone)]
struct Descriptor {
    fields: Arc<[TypeId]>,
    has_unknown: bool,
    has_key_shape: bool,
}

/// The record descriptors of one session.
#[derive(Debug, Default)]
pub struct RecordShapes(RwLock<Shapes>);

#[derive(Debug, Default)]
struct Shapes {
    named_ids: HashMap<Vec<(String, TypeId)>, i32>,
    named: HashMap<i32, Arc<[CompositeField]>>,
    ids: HashMap<Arc<[TypeId]>, i32>,
    fields: HashMap<i32, Descriptor>,
    entries: usize,
}

impl RecordShapes {
    /// The registry of environments that belong to no session.
    pub fn process() -> &'static RecordShapes {
        static SHAPES: LazyLock<RecordShapes> = LazyLock::new(Default::default);
        &SHAPES
    }

    /// Intern resolved field types. Field typmods do not affect comparison, except the typmod of a
    /// nested record, which identifies its descriptor.
    ///
    /// The result is the shapeless [`TypeId::RECORD`] when a field is still `unknown`. A full
    /// registry gives a marked record type that [`check_shape`] rejects.
    pub fn record_type(&self, fields: impl IntoIterator<Item = TypeId>) -> Result<TypeId> {
        let fields: Arc<[TypeId]> = fields
            .into_iter()
            .map(|ty| if ty.oid == oids::RECORD { ty } else { TypeId::of(ty.oid) })
            .collect();
        let poisoned = || PgError::internal("record descriptor registry is poisoned");
        // Most rows repeat a known shape, which needs only the shared lock.
        if let Some(&typmod) = self.0.read().map_err(|_| poisoned())?.ids.get(&fields) {
            return Ok(TypeId::new(oids::RECORD, typmod));
        }
        self.0.write().map_err(|_| poisoned())?.intern(fields)
    }

    /// Lookups survive a poisoned lock: descriptors are only ever added, so none is half-changed, and
    /// reporting a known shape as unknown would change how its values compare.
    fn shared(&self) -> RwLockReadGuard<'_, Shapes> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// The row type of a column definition list (`AS t(a int, b text)`): an anonymous record that also
    /// knows its field names and typmods, for functions that match input by name. The result is the
    /// shapeless [`TypeId::RECORD`] when the registry is full.
    pub fn named_record_type(&self, columns: Vec<(String, TypeId)>) -> Result<TypeId> {
        let poisoned = || PgError::internal("record descriptor registry is poisoned");
        let mut shapes = self.0.write().map_err(|_| poisoned())?;
        if let Some(&typmod) = shapes.named_ids.get(&columns) {
            return Ok(TypeId::new(oids::RECORD, typmod));
        }
        if columns.len() >= MAX_SHAPE_ENTRIES - shapes.entries {
            return Ok(TypeId::RECORD);
        }
        let Ok(typmod) = NEXT_TYPMOD.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < OVERFLOW_TYPMOD).then(|| n + 1)
        }) else {
            return Ok(TypeId::RECORD);
        };
        let fields: Arc<[CompositeField]> = columns
            .iter()
            .map(|(name, ty)| CompositeField { name: name.clone(), type_id: ty.clone(), dropped: false })
            .collect();
        shapes.entries += columns.len() + 1;
        shapes.named_ids.insert(columns, typmod);
        shapes.named.insert(typmod, fields);
        Ok(TypeId::new(oids::RECORD, typmod))
    }

    /// The fields of a [`RecordShapes::named_record_type`].
    pub fn named_fields(&self, ty: TypeId) -> Option<Arc<[CompositeField]>> {
        if ty.oid != oids::RECORD || ty.typmod < 0 {
            return None;
        }
        self.shared().named.get(&ty.typmod).cloned()
    }

    /// Field types of an anonymous record type, when its shape is known.
    pub fn field_types(&self, ty: TypeId) -> Option<Arc<[TypeId]>> {
        if ty.oid != oids::RECORD || ty.typmod < 0 {
            return None;
        }
        self.shared().fields.get(&ty.typmod).map(|d| d.fields.clone())
    }

    fn flags(&self, ty: TypeId) -> Option<(bool, bool)> {
        if ty.oid != oids::RECORD || ty.typmod < 0 {
            return None;
        }
        self.shared().fields.get(&ty.typmod).map(|d| (d.has_unknown, d.has_key_shape))
    }
}

impl Shapes {
    fn intern(&mut self, fields: Arc<[TypeId]>) -> Result<TypeId> {
        let overflow = TypeId::new(oids::RECORD, OVERFLOW_TYPMOD);
        if fields.contains(&overflow) {
            return Ok(overflow);
        }
        // Only descriptors registered here may be nested.
        if fields.iter().any(|ty| ty.oid == oids::RECORD && ty.typmod >= 0 && !self.fields.contains_key(&ty.typmod)) {
            return Err(PgError::unimplemented("TYP-50", "using an unknown nested record descriptor"));
        }
        if let Some(&typmod) = self.ids.get(&fields) {
            return Ok(TypeId::new(oids::RECORD, typmod));
        }
        let remaining = MAX_SHAPE_ENTRIES - self.entries;
        if fields.len() >= remaining {
            return Ok(overflow);
        }
        let typmod = NEXT_TYPMOD.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < OVERFLOW_TYPMOD).then(|| n + 1)
        });
        let Ok(typmod) = typmod else { return Ok(overflow) };
        self.entries += fields.len() + 1;
        self.ids.insert(fields.clone(), typmod);
        let nested = |ty: &TypeId| self.fields.get(&ty.typmod).filter(|_| ty.oid == oids::RECORD);
        let descriptor = Descriptor {
            has_unknown: fields.iter().any(|ty| ty.oid == oids::UNKNOWN || nested(ty).is_some_and(|d| d.has_unknown)),
            has_key_shape: fields.iter().all(|ty| match ty.oid {
                oids::RECORD => nested(ty).is_some_and(|d| d.has_key_shape),
                oids::RECORD_ARRAY | oids::UNKNOWN => false,
                _ => true,
            }),
            fields,
        };
        self.fields.insert(typmod, descriptor);
        Ok(TypeId::new(oids::RECORD, typmod))
    }
}

/// [`RecordShapes::record_type`] in the registry of `env`.
pub fn record_type(env: &dyn TypeEnv, fields: impl IntoIterator<Item = TypeId>) -> Result<TypeId> {
    env.record_shapes().record_type(fields)
}

/// [`RecordShapes::field_types`] in the registry of `env`.
pub fn field_types(env: &dyn TypeEnv, ty: TypeId) -> Option<Arc<[TypeId]>> {
    env.record_shapes().field_types(ty)
}

/// Whether a column anywhere in the shape is `unknown`. PG cannot compare such a column.
pub fn has_unknown(env: &dyn TypeEnv, ty: TypeId) -> bool {
    env.record_shapes().flags(ty).is_some_and(|(unknown, _)| unknown)
}

/// [`field_types`] of a record whose columns can all be compared and encoded by their types;
/// otherwise the record is handled by its values.
pub fn comparable_field_types(env: &dyn TypeEnv, ty: TypeId) -> Option<Arc<[TypeId]>> {
    field_types(env, ty).filter(|_| !has_unknown(env, ty))
}

/// 54000 for a record type whose shape could not be registered: its values must not be keyed as
/// if their column types had never been declared.
pub fn check_shape(ty: TypeId) -> Result<()> {
    if ty.oid == oids::RECORD && ty.typmod == OVERFLOW_TYPMOD {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many distinct record types"));
    }
    Ok(())
}

/// Whether values of `ty` can be turned into key bytes: a record, and every record nested in it,
/// must name its field types, and arrays of records have none. Other types are not judged here.
pub fn has_key_shape(env: &dyn TypeEnv, ty: TypeId) -> bool {
    match ty.oid {
        oids::RECORD => env.record_shapes().flags(ty).is_some_and(|(_, keyed)| keyed),
        oids::RECORD_ARRAY | oids::UNKNOWN => false,
        _ => true,
    }
}

pub(crate) fn field_count_mismatch() -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, "record value does not match its column count")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_reuses_exact_descriptors_and_preserves_nested_shapes() {
        let shapes = RecordShapes::default();
        let narrow = shapes.record_type([TypeId::INT4]).unwrap();
        let wide = shapes.record_type([TypeId::INT8]).unwrap();
        assert_ne!(narrow, wide);
        assert_eq!(narrow, shapes.record_type([TypeId::INT4]).unwrap());
        let nested = shapes.record_type([wide]).unwrap();
        assert_eq!(shapes.field_types(nested).as_deref(), Some([wide].as_slice()));
    }

    #[test]
    fn registries_do_not_resolve_each_others_typmods() {
        let (mine, other) = (RecordShapes::default(), RecordShapes::default());
        let ty = mine.record_type([TypeId::INT4]).unwrap();
        assert_ne!(ty, other.record_type([TypeId::INT8]).unwrap());
        assert!(other.field_types(ty).is_none());
        assert!(other.record_type([ty]).is_err());
    }

    #[test]
    fn key_shape_requires_every_nested_descriptor() {
        let env = crate::registry::builtin_env();
        let known = record_type(env, [TypeId::INT4]).unwrap();
        assert!(has_key_shape(env, record_type(env, [known]).unwrap()));
        assert!(!has_key_shape(env, TypeId::RECORD));
        assert!(!has_key_shape(env, record_type(env, [TypeId::RECORD]).unwrap()));
        assert!(!has_key_shape(env, record_type(env, [TypeId::of(oids::RECORD_ARRAY)]).unwrap()));
    }

    #[test]
    fn shared_nested_shapes_are_not_walked_as_a_tree() {
        let env = crate::registry::builtin_env();
        let mut known = record_type(env, [TypeId::INT4]).unwrap();
        let mut unknown = record_type(env, [known, TypeId::of(oids::RECORD_ARRAY)]).unwrap();
        // 2^64 paths lead to the innermost columns.
        for _ in 0..64 {
            known = record_type(env, [known, known]).unwrap();
            unknown = record_type(env, [unknown, unknown]).unwrap();
        }
        assert!(has_key_shape(env, known) && !has_unknown(env, known));
        assert!(!has_key_shape(env, unknown) && !has_unknown(env, unknown));
    }

    #[test]
    fn full_registry_keeps_existing_ids() {
        let mut shapes = Shapes { entries: MAX_SHAPE_ENTRIES - 2, ..Shapes::default() };
        let fields: Arc<[TypeId]> = vec![TypeId::INT4].into();
        let known = shapes.intern(fields.clone()).unwrap();
        let overflow = shapes.intern(vec![TypeId::INT8].into()).unwrap();
        assert_eq!(check_shape(overflow).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
        // A row nesting it is equally unusable, not an internal error.
        assert_eq!(shapes.intern(vec![overflow].into()).unwrap(), overflow);
        assert_eq!(shapes.intern(fields).unwrap(), known);
        assert!(check_shape(known).is_ok() && check_shape(TypeId::RECORD).is_ok());
    }
}
