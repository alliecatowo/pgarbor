//! Catalog object model (CAT-01, CAT-03, CAT-04, CAT-10). Plain serde data; frozen (v1).
//!
//! | Object | Struct | Persisted kind byte (`persist::keys`) |
//! |---|---|---|
//! | schema | [`Namespace`] | `b'n'` |
//! | table / view / matview / composite type / partitioned table | [`Relation`] | `b'r'` |
//! | index | [`Index`] | `b'i'` |
//! | sequence | [`Sequence`] | `b'S'` |
//! | enum / domain | [`TypeObj`] | `b't'` |
//! | constraint | [`Constraint`] | `b'c'` |
//! | function / procedure | [`Function`] | `b'f'` |
//! | role | [`Role`] | `b'a'` |
//! | role membership | [`RoleMembership`] | `b'm'` |
//! | database | [`Database`] | `b'd'` |
//! | description (COMMENT ON) | `String` | `b'D'` (key = `DescriptionKey`) |
//! | security label (SECURITY LABEL) | `String` | `b'L'` (key = `SecLabelKey`) |
//! | planner statistics of a relation | [`RelationStats`] | `b's'` (key = the relation's OID) |
//! | operator / aggregate def / opfamily / opclass / cast / conversion / collation / extension | [`ExtObject`] | `b'x'` |
pub mod common;
pub mod constraint;
pub mod ext;
pub mod function;
pub mod index;
pub mod namespace;
pub mod object;
pub mod relation;
pub mod sequence;
pub mod stats;
pub mod types;

pub use common::{
    acl_mode, class_oid, Acl, AclItem, DepType, DescriptionKey, DropBehavior, SecLabelKey, ObjClass, ObjectAddress, StoredCast, StoredExpr, LostColumn, RelShape,
    ACL_ALL_RIGHTS_STR,
};
pub use ext::{
    BuiltinNamed, BuiltinOperatorLink,
    AccessMethod, AggregateDef, AmOpEntry, AmProcEntry, BuiltinObjectAcl, BuiltinRelationAcl, DependEdits, DependRow, SharedDependRow, BuiltinRoutineAcl, BuiltinSchemaAcl, CastDef, Collation, Conversion, ExtObject, Extension, Language, OpClass,
    OpFamily,
    ForeignDataWrapper, ForeignServer, GenericOptions, Operator, Transform, TypeAcl, UserMapping,
};
pub use constraint::{Constraint, ConstraintKind, FkAction, FkMatch, ForeignKey};
pub use function::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function};
pub use index::{Index, IndexKey, IndexMethod, IndexState};
pub use namespace::{Database, Namespace, Role, RoleMembership, Tablespace};
pub use object::{CatalogObject, ObjKind, ParameterAcl, ReplicationOrigin, Trigger, TriggerEnabled, TriggerEvent, TriggerTiming};
pub use relation::{SYSTEM_COLUMNS, ForeignTable, ToastTable,
    Column, ColumnDefault, GeneratedKind, Identity, IdentityKind, PartitionKey, Persistence, Policy, RelKind, Relation,
    ReplicaIdentity, Rule, ViewDef,
};
pub use sequence::Sequence;
pub use stats::{
    ColumnStats, DependencyItem, ExtendedStats, IndexStats, McvItem, NDistinctItem, RelationStats, StatSlot, StatisticExt,
};
pub use types::{BaseTypeDef, RangeTypeDef, EnumLabelDef, TypeDef, TypeObj};

/// Whether a `filenode` field still stands for the object's own OID.
pub(crate) fn no_filenode(filenode: &pgarbor_common::Oid) -> bool {
    *filenode == 0
}
