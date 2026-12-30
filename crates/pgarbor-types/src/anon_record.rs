//! Static field types of anonymous `record` values, used only to build grouping and deduplication
//! keys (`keycodec`). Comparison operators do not read them.
//!
//! A typmod names a descriptor interned in a [`RecordShapes`] registry, one per session as in PG
//! (`TypeEnv::record_shapes`). IDs are never recycled while the registry lives, because a prepared
//! expression can retain a typmod without retaining the descriptor itself. They are unique across
//! registries, so a typmod looked up in the wrong one is unknown rather than another shape.
use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock, RwLockReadGuard};

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::context::TypeEnv;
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
    /// Column names of a shape taken from a row source; None for `ROW(..)`, whose columns are `fN`.
    names: Option<Arc<[String]>>,
}

/// Field types and, for a named shape, column names.
type ShapeKey = (Arc<[TypeId]>, Option<Arc<[String]>>);

/// The record descriptors of one session, and the warnings that reading its records raised.
#[derive(Debug, Default)]
pub struct RecordShapes(RwLock<Shapes>, Mutex<Vec<PgError>>);

#[derive(Debug, Default)]
struct Shapes {
    ids: HashMap<ShapeKey, i32>,
    fields: HashMap<i32, Descriptor>,
    entries: usize,
}

impl RecordShapes {
    /// The registry of environments that belong to no session.
    pub fn process() -> &'static RecordShapes {
        static SHAPES: LazyLock<RecordShapes> = LazyLock::new(Default::default);
        &SHAPES
    }

    /// Keeps a warning until the session next collects its messages: type input and output have no
    /// other way to the client.
    pub fn warn(&self, warning: PgError) {
        self.1.lock().unwrap_or_else(PoisonError::into_inner).push(warning);
    }

    pub fn take_warnings(&self) -> Vec<PgError> {
        std::mem::take(&mut *self.1.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Intern resolved field types. Field typmods do not affect comparison, except the typmod of a
    /// nested record or array of records, which identifies its descriptor.
    ///
    /// The result is the shapeless [`TypeId::RECORD`] when a field is still `unknown`. A full
    /// registry gives a marked record type that [`check_shape`] rejects.
    pub fn record_type(&self, fields: impl IntoIterator<Item = TypeId>) -> Result<TypeId> {
        self.shape_type(fields, None)
    }

    /// [`Self::record_type`] of a row whose columns have names (PG's blessed tuple descriptor).
    pub fn named_record_type(&self, columns: impl IntoIterator<Item = (String, TypeId)>) -> Result<TypeId> {
        let (names, fields): (Vec<String>, Vec<TypeId>) = columns.into_iter().unzip();
        self.shape_type(fields, Some(names.into()))
    }

    fn shape_type(&self, fields: impl IntoIterator<Item = TypeId>, names: Option<Arc<[String]>>) -> Result<TypeId> {
        let fields: Arc<[TypeId]> = fields
            .into_iter()
            // A named shape keeps column typmods, which conversion into its columns applies.
            .map(|ty| if is_record(ty) || names.is_some() { ty } else { TypeId::of(ty.oid) })
            .collect();
        let poisoned = || PgError::internal("record descriptor registry is poisoned");
        // Most rows repeat a known shape, which needs only the shared lock.
        if let Some(&typmod) = self.0.read().map_err(|_| poisoned())?.ids.get(&(fields.clone(), names.clone())) {
            return Ok(TypeId::new(oids::RECORD, typmod));
        }
        self.0.write().map_err(|_| poisoned())?.intern(fields, names)
    }

    /// Column names and types of a named record type.
    pub fn named_fields(&self, ty: TypeId) -> Option<Vec<(String, TypeId)>> {
        if ty.oid != oids::RECORD || ty.typmod < 0 {
            return None;
        }
        let shapes = self.shared();
        let descriptor = shapes.fields.get(&ty.typmod)?;
        let names = descriptor.names.as_ref()?;
        Some(names.iter().cloned().zip(descriptor.fields.iter().copied()).collect())
    }

    /// Lookups survive a poisoned lock: descriptors are only ever added, so none is half-changed, and
    /// reporting a known shape as unknown would change how its values compare.
    fn shared(&self) -> RwLockReadGuard<'_, Shapes> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Field types of an anonymous record type, when its shape is known.
    pub fn field_types(&self, ty: TypeId) -> Option<Arc<[TypeId]>> {
        if ty.oid != oids::RECORD || ty.typmod < 0 {
            return None;
        }
        self.shared().fields.get(&ty.typmod).map(|d| d.fields.clone())
    }

    fn flags(&self, ty: TypeId) -> Option<(bool, bool)> {
        if !is_record(ty) || ty.typmod < 0 {
            return None;
        }
        self.shared().fields.get(&ty.typmod).map(|d| (d.has_unknown, d.has_key_shape))
    }
}

impl Shapes {
    fn intern(&mut self, fields: Arc<[TypeId]>, names: Option<Arc<[String]>>) -> Result<TypeId> {
        let overflow = TypeId::new(oids::RECORD, OVERFLOW_TYPMOD);
        if fields.iter().any(|ty| is_record(*ty) && ty.typmod == OVERFLOW_TYPMOD) {
            return Ok(overflow);
        }
        // Only descriptors registered here may be nested.
        if fields.iter().any(|ty| is_record(*ty) && ty.typmod >= 0 && !self.fields.contains_key(&ty.typmod)) {
            return Err(PgError::unimplemented("TYP-50", "using an unknown nested record descriptor"));
        }
        let key = (fields.clone(), names.clone());
        if let Some(&typmod) = self.ids.get(&key) {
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
        self.ids.insert(key, typmod);
        let nested = |ty: &TypeId| self.fields.get(&ty.typmod).filter(|_| is_record(*ty));
        let descriptor = Descriptor {
            has_unknown: fields.iter().any(|ty| ty.oid == oids::UNKNOWN || nested(ty).is_some_and(|d| d.has_unknown)),
            has_key_shape: fields.iter().all(|ty| match ty.oid {
                oids::RECORD | oids::RECORD_ARRAY => nested(ty).is_some_and(|d| d.has_key_shape),
                oids::UNKNOWN => false,
                _ => true,
            }),
            fields,
            names,
        };
        self.fields.insert(typmod, descriptor);
        Ok(TypeId::new(oids::RECORD, typmod))
    }
}

/// `record`, or `record[]`, whose typmod names the shape all its elements share.
fn is_record(ty: TypeId) -> bool {
    matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY)
}

/// The element type of an array type `ty` whose values hold elements of `elem`, with the shape of records.
pub fn element_type(ty: TypeId, elem: Oid) -> TypeId {
    if ty.oid == oids::RECORD_ARRAY && elem == oids::RECORD { TypeId::new(elem, ty.typmod) } else { TypeId::of(elem) }
}

/// The result `ret` of a built-in polymorphic function or operator over arguments of the types `args`:
/// the records of an array of records come from the arguments, so it has the shape they all share.
pub fn result_type(ret: TypeId, args: impl IntoIterator<Item = TypeId>) -> TypeId {
    if ret.oid != oids::RECORD_ARRAY {
        return ret;
    }
    let mut shapes = args.into_iter().filter(|ty| is_record(*ty)).map(|ty| ty.typmod);
    match shapes.next() {
        Some(first) if shapes.all(|other| other == first) => TypeId::new(ret.oid, first),
        _ => ret,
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
/// otherwise the record is handled by its values. For an array of records, those of its elements.
pub fn comparable_field_types(env: &dyn TypeEnv, ty: TypeId) -> Option<Arc<[TypeId]>> {
    let ty = if ty.oid == oids::RECORD_ARRAY { element_type(ty, oids::RECORD) } else { ty };
    field_types(env, ty).filter(|_| !has_unknown(env, ty))
}

/// 54000 for a record type whose shape could not be registered: its values must not be keyed as
/// if their column types had never been declared.
pub fn check_shape(ty: TypeId) -> Result<()> {
    if is_record(ty) && ty.typmod == OVERFLOW_TYPMOD {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many distinct record types"));
    }
    Ok(())
}

/// Whether values of `ty` can be turned into key bytes: a record, and every record nested in it,
/// also in an array, must name its field types. Other types are not judged here.
pub fn has_key_shape(env: &dyn TypeEnv, ty: TypeId) -> bool {
    match ty.oid {
        oids::RECORD | oids::RECORD_ARRAY => env.record_shapes().flags(ty).is_some_and(|(_, keyed)| keyed),
        oids::UNKNOWN => false,
        _ => true,
    }
}

/// Infer a datum's PostgreSQL type when a record lacks a declared field type (e.g. `unknown`
/// literal or an unregistered anonymous `Datum::Record`).
pub(crate) fn infer_field_type(env: &dyn TypeEnv, d: &crate::Datum) -> TypeId {
    use crate::Datum;
    let oid = match d {
        Datum::Bool(_) => oids::BOOL,
        Datum::Char(_) => oids::CHAR,
        Datum::Int2(_) => oids::INT2,
        Datum::Int4(_) => oids::INT4,
        Datum::Int8(_) => oids::INT8,
        Datum::Float4(_) => oids::FLOAT4,
        Datum::Float8(_) => oids::FLOAT8,
        Datum::Text(_) => oids::TEXT,
        Datum::Bytea(_) => oids::BYTEA,
        Datum::Oid(_) => oids::OID,
        Datum::Date(_) => oids::DATE,
        Datum::Time(_) => oids::TIME,
        Datum::TimeTz(_, _) => oids::TIMETZ,
        Datum::Timestamp(_) => oids::TIMESTAMP,
        Datum::TimestampTz(_) => oids::TIMESTAMPTZ,
        Datum::Interval(_) => oids::INTERVAL,
        Datum::Uuid(_) => oids::UUID,
        Datum::Numeric(_) => oids::NUMERIC,
        Datum::Json(_) => oids::JSON,
        Datum::Jsonb(_) => oids::JSONB,
        Datum::Bits(_) => oids::VARBIT,
        Datum::TsVector(_) => oids::TSVECTOR,
        Datum::TsQuery(_) => oids::TSQUERY,
        Datum::Range(r) => r.type_oid,
        Datum::Multirange(m) => m.type_oid,
        Datum::Geo(g) => g.type_oid(),
        Datum::Inet(_) => oids::INET,
        Datum::MacAddr(_) => oids::MACADDR,
        Datum::MacAddr8(_) => oids::MACADDR8,
        Datum::Record(_) => oids::RECORD,
        Datum::Array(a) => crate::registry::array_type_of(env, a.elem).unwrap_or(oids::ANYARRAY),
        Datum::Null => oids::TEXT,
    };
    TypeId::of(oid)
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
        let known = shapes.intern(fields.clone(), None).unwrap();
        let overflow = shapes.intern(vec![TypeId::INT8].into(), None).unwrap();
        assert_eq!(check_shape(overflow).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
        // A row nesting it is equally unusable, not an internal error.
        assert_eq!(shapes.intern(vec![overflow].into(), None).unwrap(), overflow);
        assert_eq!(shapes.intern(fields, None).unwrap(), known);
        assert!(check_shape(known).is_ok() && check_shape(TypeId::RECORD).is_ok());
    }
}
