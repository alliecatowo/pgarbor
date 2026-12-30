//! [`CatalogSnapshot`]: an immutable, indexed, cheaply clonable (`Arc`) view of one branch's
//! catalog at one catalog version. Fully implemented accessors; index construction is
//! `snapshot::build` (lease CAT-02).
//!
//! Lifetime / invalidation (CAT-12):
//! - The engine loads a snapshot per branch state and caches it by `CatalogVersion`
//!   (`crate::cache`). A session takes `Arc` clones; statements never see a snapshot change under
//!   them.
//! - A transaction that runs DDL works on a private copy (`CatalogTxn`), whose
//!   `snapshot()` reflects its own uncommitted changes; other sessions keep their snapshot until
//!   they see the committed version change.
//!
//! Builtin objects are merged in by `build`: `namespaces`/`roles`/`databases` maps contain the
//! builtin rows (converted to model structs) plus persisted ones; relations fall back to
//! `builtin::builtin_relation`; builtin TYPES/PROCS stay in `pgarbor_types::catalog_data` and are
//! reached through `CatalogEnv` (TypeEnv) and `resolve`.
use crate::builtin::{self, system_toasts};
use crate::data::CatalogData;
use crate::model::*;
use crate::persist::{self, CatalogVersion};
use pgarbor_common::{KvRead, Oid, Result};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, OnceLock};

/// What a pg_class OID / name refers to.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClassRef {
    /// A `Relation` (user or builtin system table/view).
    Relation(Oid),
    Index(Oid),
    Sequence(Oid),
    /// A builtin system index (only a `builtin::SystemRel`).
    SystemIndex(Oid),
}

impl ClassRef {
    pub fn oid(self) -> Oid {
        match self {
            ClassRef::Relation(o) | ClassRef::Index(o) | ClassRef::Sequence(o) | ClassRef::SystemIndex(o) => o,
        }
    }
}

/// What defines a USER type OID (builtin types are in `pgarbor_types::catalog_data::TYPES`).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UserTypeRef {
    /// Enum / domain `TypeObj`.
    Type(Oid),
    /// The array type of an enum/domain (`_mood`); payload = element type OID.
    TypeArray(Oid),
    /// A relation's rowtype (composite, `typrelid` = payload relation OID).
    RowType(Oid),
    /// The array of a relation's rowtype (`_t`); payload = relation OID.
    RowTypeArray(Oid),
}

/// Secondary indexes built by `snapshot::build` (CAT-02). Names are exact (already case-folded).
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct SnapshotIndexes {
    /// Builtin + persisted schemas.
    pub namespaces: HashMap<Oid, Namespace>,
    pub namespace_by_name: HashMap<String, Oid>,
    /// pg_class name space for USER objects and TOAST objects: namespace OID → (relname → object).
    /// Builtin system tables/views/indexes live in the process-wide `builtin_class_by_name()` map.
    pub class_by_name: HashMap<Oid, HashMap<String, ClassRef>>,
    /// pg_type name space of USER types: (namespace, typname) → type OID (enums, domains, their
    /// arrays `_x`, rowtypes, rowtype arrays). Builtin type names are not in this map.
    pub type_by_name: HashMap<(Oid, String), Oid>,
    /// USER type OID → definition.
    pub user_types: HashMap<Oid, UserTypeRef>,
    /// table OID → its indexes (sorted by OID).
    pub indexes_by_table: HashMap<Oid, Vec<Oid>>,
    /// The TOAST tables of `data.relations` and their indexes, by their own OIDs.
    pub toast_tables: HashMap<Oid, Relation>,
    /// Built-in relations with the ACLs GRANT and REVOKE left on them.
    pub regranted: HashMap<Oid, Relation>,
    pub toast_indexes: HashMap<Oid, Index>,
    /// table OID → its constraints (sorted by OID).
    pub constraints_by_table: HashMap<Oid, Vec<Oid>>,
    /// table OID → its triggers, in name order (the order they fire in).
    pub triggers_by_table: HashMap<Oid, Vec<Oid>>,
    /// domain type OID → its constraints (sorted by OID).
    pub constraints_by_domain: HashMap<Oid, Vec<Oid>>,
    /// referenced table OID → FK constraints pointing at it (sorted by OID).
    pub fks_referencing: HashMap<Oid, Vec<Oid>>,
    /// (table, attnum) → sequences OWNED BY that column (serial / identity).
    pub sequences_by_owner: HashMap<(Oid, i16), Vec<Oid>>,
    /// (namespace, name) → user functions with that name (sorted by OID).
    pub functions_by_name: HashMap<(Oid, String), Vec<Oid>>,
    /// Builtin + persisted roles.
    pub roles: HashMap<Oid, Role>,
    pub role_by_name: HashMap<String, Oid>,
    /// Builtin + persisted databases.
    pub databases: HashMap<Oid, Database>,
    pub database_by_name: HashMap<String, Oid>,
    /// Builtin + persisted tablespaces.
    pub tablespaces: std::collections::BTreeMap<Oid, Tablespace>,
    /// pg_enum label OID → enum type OID.
    pub enum_label_owner: HashMap<Oid, Oid>,
    /// pg_attrdef OID → (relation, attnum).
    pub attrdef_owner: HashMap<Oid, (Oid, i16)>,
}

/// Immutable lookup map for `builtin::SYSTEM_RELS`: (namespace, relname) → `ClassRef`.
pub(crate) fn builtin_class_by_name() -> &'static HashMap<(Oid, &'static str), ClassRef> {
    static BUILTIN_CLASS_BY_NAME: OnceLock<HashMap<(Oid, &'static str), ClassRef>> = OnceLock::new();
    BUILTIN_CLASS_BY_NAME.get_or_init(|| {
        let mut map = HashMap::with_capacity(builtin::SYSTEM_RELS.len());
        for r in builtin::SYSTEM_RELS.iter() {
            let c = if r.kind == b'i' { ClassRef::SystemIndex(r.oid) } else { ClassRef::Relation(r.oid) };
            map.insert((r.namespace, r.name), c);
        }
        map
    })
}

/// Snapshot internals (shared behind an `Arc`).
#[derive(Debug)]
pub struct SnapshotInner {
    pub version: CatalogVersion,
    pub data: CatalogData,
    pub idx: SnapshotIndexes,
    /// Built on first use by [`CatalogSnapshot::type_order`].
    pub(crate) type_orders: std::sync::OnceLock<HashMap<Oid, pgarbor_types::contrib::Order>>,
    /// [`CatalogSnapshot::user_columns`], counted at its first use.
    user_columns: std::sync::OnceLock<usize>,
}

/// Immutable catalog snapshot. `Clone` is an `Arc` clone.
// CONTRACT
#[derive(Clone, Debug)]
pub struct CatalogSnapshot {
    pub(crate) inner: Arc<SnapshotInner>,
    /// Partitions with a pending detach that began after the reader's data snapshot, which still reads
    /// them ([`CatalogSnapshot::as_read_from`]).
    still_read: Option<Arc<BTreeSet<Oid>>>,
}

thread_local! {
    static LOADS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl CatalogSnapshot {
    /// How many catalogs this thread has read from storage, each at a cost that grows with the catalog.
    /// Tests compare two readings to see that a statement builds no more than it needs.
    pub fn loads_on_this_thread() -> u64 {
        LOADS.with(std::cell::Cell::get)
    }

    /// The columns of all the relations, which the planner asks for at each scan of `pg_attribute`.
    pub fn user_columns(&self) -> usize {
        *self.inner.user_columns.get_or_init(|| self.data().relations.values().map(|r| r.columns.len()).sum())
    }

    /// Load from storage: `read_version` + `load_data` + [`CatalogSnapshot::build`].
    pub fn load(kv: &dyn KvRead) -> Result<CatalogSnapshot> {
        LOADS.with(|loads| loads.set(loads.get() + 1));
        let version = persist::read_version(kv)?;
        let data = persist::load_data(kv)?;
        crate::ri_rows::upgrade(version, CatalogSnapshot::build(version, data)?)
    }

    /// Wrap already-built parts (used by `build`).
    pub fn from_parts(version: CatalogVersion, data: CatalogData, idx: SnapshotIndexes) -> CatalogSnapshot {
        let inner = Arc::new(SnapshotInner { version, data, idx, type_orders: Default::default(), user_columns: Default::default() });
        CatalogSnapshot { inner, still_read: None }
    }

    pub fn version(&self) -> CatalogVersion {
        self.inner.version
    }
    /// Persisted objects.
    pub fn data(&self) -> &CatalogData {
        &self.inner.data
    }
    /// Secondary indexes.
    pub fn indexes(&self) -> &SnapshotIndexes {
        &self.inner.idx
    }
    /// True when both handles share the same snapshot allocation.
    pub fn ptr_eq(&self, other: &CatalogSnapshot) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// This catalog with new statistics of one relation, written by the transaction that reads it under `stamp`.
    pub fn with_statistics(&self, stats: RelationStats, stamp: u64) -> CatalogSnapshot {
        let mut data = self.inner.data.clone();
        data.stats.insert(stats.relation, Arc::new(stats));
        data.stats_stamp.1 = stamp;
        let inner = SnapshotInner { version: self.inner.version, data, idx: self.inner.idx.clone(), type_orders: Default::default(), user_columns: Default::default() };
        CatalogSnapshot { inner: Arc::new(inner), still_read: self.still_read.clone() }
    }

    /// Whether [`Self::as_read_from`] left a partition in that the catalog has as being detached.
    pub fn reads_detaching(&self) -> bool {
        self.still_read.is_some()
    }

    /// This catalog for a transaction that reads its rows as of an older snapshot, when the catalog was
    /// `then`: a partition whose detach was not pending yet is still one it reads (PG
    /// `find_inheritance_children_extended`, which looks at the snapshot).
    pub fn as_read_from(self, then: &CatalogSnapshot) -> CatalogSnapshot {
        let attached_then = |r: &&Relation| {
            r.detach_pending && then.relation(r.oid).is_some_and(|old| !old.detach_pending && old.partition_of == r.partition_of)
        };
        let still: BTreeSet<Oid> = self.user_relations().filter(attached_then).map(|r| r.oid).collect();
        CatalogSnapshot { inner: self.inner, still_read: (!still.is_empty()).then(|| Arc::new(still)) }
    }
    /// Whether queries on both snapshots read the same partitions, if the catalogs are the same.
    pub fn reads_same_partitions(&self, other: &CatalogSnapshot) -> bool {
        self.still_read == other.still_read
    }
    /// The partitions with a pending detach that are read all the same.
    pub(crate) fn still_read(&self) -> impl Iterator<Item = Oid> + '_ {
        self.still_read.iter().flat_map(|set| set.iter().copied())
    }
    /// Whether `rel` is a partition that is no longer read through its parent, because it is being
    /// detached concurrently.
    pub fn is_leaving(&self, rel: &Relation) -> bool {
        rel.detach_pending && !self.still_read.as_ref().is_some_and(|set| set.contains(&rel.oid))
    }

    // ----------------------------------------------------------- schemas

    pub fn namespace(&self, oid: Oid) -> Option<&Namespace> {
        self.inner.idx.namespaces.get(&oid)
    }
    pub fn namespace_by_name(&self, name: &str) -> Option<&Namespace> {
        self.inner.idx.namespace_by_name.get(name).and_then(|o| self.namespace(*o))
    }
    /// All schemas sorted by OID.
    pub fn namespaces(&self) -> Vec<&Namespace> {
        let mut v: Vec<&Namespace> = self.inner.idx.namespaces.values().collect();
        v.sort_by_key(|n| n.oid);
        v
    }

    // ----------------------------------------------------------- pg_class objects

    /// The tables made with `CREATE TABLE ... OF` from the composite type relation `composite`.
    pub fn typed_tables_of(&self, composite: Oid) -> Vec<Oid> {
        let Some(rowtype) = self.relation(composite).map(|r| r.rowtype) else { return Vec::new() };
        self.user_relations().filter(|r| r.of_type == Some(rowtype)).map(|r| r.oid).collect()
    }

    /// User relation or builtin system table/view.
    /// `relfilenode` of an object with storage: its OID until a rewrite gave it another.
    pub fn filenode_of(&self, oid: Oid) -> Oid {
        let stored = self.relation(oid).map(|r| r.filenode).or_else(|| self.index(oid).map(|i| i.filenode));
        stored.filter(|&filenode| filenode != 0).unwrap_or(oid)
    }

    pub fn relation(&self, oid: Oid) -> Option<&Relation> {
        let toast = || self.inner.idx.toast_tables.get(&oid).or_else(|| system_toasts::system_toast_table(oid));
        let builtin = || self.inner.idx.regranted.get(&oid).or_else(|| builtin::builtin_relation(oid));
        self.inner.data.relations.get(&oid).or_else(builtin).or_else(toast)
    }
    pub fn index(&self, oid: Oid) -> Option<&Index> {
        let toast = || self.inner.idx.toast_indexes.get(&oid).or_else(|| system_toasts::system_toast_index(oid));
        self.inner.data.indexes.get(&oid).or_else(toast)
    }
    /// The TOAST tables of all relations and their indexes, which `data` does not list.
    pub fn toast_tables(&self) -> impl Iterator<Item = &Relation> {
        let system = system_toasts::system_toasts()
            .iter()
            .map(|t| self.inner.idx.regranted.get(&t.0.oid).unwrap_or(&t.0));
        self.inner.idx.toast_tables.values().chain(system)
    }
    pub fn toast_indexes(&self) -> impl Iterator<Item = &Index> {
        self.inner.idx.toast_indexes.values().chain(system_toasts::system_toasts().iter().map(|t| &t.1))
    }
    /// The relation whose TOAST table is `toast`.
    pub fn toast_owner(&self, toast: Oid) -> Option<&Relation> {
        let owned = |r: &&Relation| r.toast.as_ref().is_some_and(|t| t.table == toast);
        let system = || system_toasts::toasted_catalog(toast).and_then(builtin::builtin_relation);
        self.inner.data.relations.values().find(owned).or_else(system)
    }
    pub fn sequence(&self, oid: Oid) -> Option<&Sequence> {
        self.inner.data.sequences.get(&oid)
    }
    /// What a pg_class OID is.
    pub fn class(&self, oid: Oid) -> Option<ClassRef> {
        if self.relation(oid).is_some() {
            Some(ClassRef::Relation(oid))
        } else if self.index(oid).is_some() {
            Some(ClassRef::Index(oid))
        } else if self.inner.data.sequences.contains_key(&oid) {
            Some(ClassRef::Sequence(oid))
        } else if builtin::system_rel(oid).is_some_and(|r| r.kind == b'i') {
            Some(ClassRef::SystemIndex(oid))
        } else {
            None
        }
    }
    /// (namespace, relname, relkind) of any pg_class OID.
    pub fn class_identity(&self, oid: Oid) -> Option<(Oid, &str, RelKind)> {
        match self.class(oid)? {
            ClassRef::Relation(o) => self.relation(o).map(|r| (r.namespace, r.name.as_str(), r.kind)),
            ClassRef::Index(o) => self.index(o).map(|i| {
                let partitioned = self.relation(i.table).is_some_and(|t| t.kind == RelKind::PartitionedTable);
                let kind = if partitioned { RelKind::PartitionedIndex } else { RelKind::Index };
                (i.namespace, i.name.as_str(), kind)
            }),
            ClassRef::Sequence(o) => self.sequence(o).map(|s| (s.namespace, s.name.as_str(), RelKind::Sequence)),
            ClassRef::SystemIndex(o) => builtin::system_rel(o).map(|r| (r.namespace, r.name, RelKind::Index)),
        }
    }
    /// pg_class lookup by exact (namespace, name). Zero-allocation on `&str`.
    pub fn class_in_namespace(&self, namespace: Oid, name: &str) -> Option<ClassRef> {
        self.inner
            .idx
            .class_by_name
            .get(&namespace)
            .and_then(|ns| ns.get(name))
            .copied()
            .or_else(|| builtin_class_by_name().get(&(namespace, name)).copied())
    }
    /// Indexes of a table (sorted by OID).
    pub fn indexes_of(&self, table: Oid) -> Vec<&Index> {
        self.inner
            .idx
            .indexes_by_table
            .get(&table)
            .map(|v| v.iter().filter_map(|o| self.index(*o)).collect())
            .unwrap_or_default()
    }
    /// Sequences OWNED BY (table, attnum).
    pub fn sequences_owned_by(&self, table: Oid, attnum: i16) -> Vec<&Sequence> {
        self.inner
            .idx
            .sequences_by_owner
            .get(&(table, attnum))
            .map(|v| v.iter().filter_map(|o| self.sequence(*o)).collect())
            .unwrap_or_default()
    }
    /// All user relations (tables, views, ...) sorted by OID (builtins excluded).
    pub fn user_relations(&self) -> impl Iterator<Item = &Relation> {
        self.inner.data.relations.values()
    }
    /// Direct inheritance children (including partitions) of `parent`, sorted by OID
    /// (amendment pgarbor-catalog-09). Without a partition that is being detached.
    pub fn inheritance_children(&self, parent: Oid) -> Vec<Oid> {
        let children = self.user_relations().filter(|r| r.inherits.contains(&parent));
        children.filter(|r| !self.is_leaving(r)).map(|r| r.oid).collect()
    }
    /// Whether an ancestor of `rel` has the row type `rowtype`: `rel` is then in its [`Self::inheritance_tree`].
    pub(crate) fn inherits_rowtype(&self, rel: Oid, rowtype: Oid) -> bool {
        let mut pending = vec![rel];
        let mut seen = Vec::new();
        while let Some(oid) = pending.pop() {
            let Some(r) = self.relation(oid).filter(|r| !self.is_leaving(r)) else { continue };
            for parent in &r.inherits {
                if seen.contains(parent) {
                    continue;
                }
                seen.push(*parent);
                if self.relation(*parent).is_some_and(|p| p.rowtype == rowtype) {
                    return true;
                }
                pending.push(*parent);
            }
        }
        false
    }
    /// `parent` followed by all its descendants, each once, in breadth-first order (PG
    /// `find_all_inheritors`). Partitions of a partitioned table are listed in bound order.
    pub fn inheritance_tree(&self, parent: Oid) -> Vec<Oid> {
        let mut out = vec![parent];
        let mut i = 0;
        while i < out.len() {
            let p = out[i];
            for c in self.ordered_children(p) {
                if !out.contains(&c) {
                    out.push(c);
                }
            }
            i += 1;
        }
        out
    }
    /// Direct children in scan order: partitions by bound (list/range), others by OID.
    pub fn ordered_children(&self, parent: Oid) -> Vec<Oid> {
        let children = self.inheritance_children(parent);
        match self.relation(parent) {
            Some(r) if r.partition_key.is_some() => crate::partition::order_partitions(self, r, children),
            _ => children,
        }
    }
    /// All partitions of `parent` in bound order, also one that is being detached.
    pub fn ordered_partitions(&self, parent: &Relation) -> Vec<Oid> {
        let is_partition = |r: &&Relation| r.partition_of.as_ref().is_some_and(|(p, _)| *p == parent.oid);
        let partitions = self.user_relations().filter(is_partition).map(|r| r.oid).collect();
        crate::partition::order_partitions(self, parent, partitions)
    }
    /// The partitioned table or index `rel` is a partition of, until its detach is complete.
    pub fn partition_parent(&self, rel: Oid) -> Option<Oid> {
        match self.index(rel) {
            Some(index) => (index.parent != 0).then_some(index.parent),
            None => self.relation(rel)?.partition_of.as_ref().map(|(parent, _)| *parent),
        }
    }
    /// Direct partitions of a partitioned table or index in OID order (PG
    /// `find_inheritance_children`).
    pub fn partition_children(&self, parent: Oid) -> Vec<Oid> {
        if self.index(parent).is_some() {
            return self.inner.data.indexes.values().filter(|i| i.parent == parent).map(|i| i.oid).collect();
        }
        let is_partition = |r: &&Relation| r.partition_of.as_ref().is_some_and(|(p, _)| *p == parent);
        self.user_relations().filter(is_partition).filter(|r| !self.is_leaving(r)).map(|r| r.oid).collect()
    }
    /// Whether `rel` is a partitioned table, or an index of one.
    pub fn is_partitioned(&self, rel: Oid) -> bool {
        let table = self.index(rel).map_or(rel, |i| i.table);
        self.relation(table).is_some_and(|r| r.kind == RelKind::PartitionedTable)
    }
    /// [`CatalogSnapshot::partition_ancestors`] up to a partition that is being detached (PG
    /// `get_partition_ancestors`).
    pub fn attached_ancestors(&self, rel: Oid) -> Vec<Oid> {
        let mut out = self.partition_ancestors(rel);
        let leaving = |oid: Oid| self.relation(oid).is_some_and(|r| r.detach_pending);
        let line = std::iter::once(rel).chain(out.iter().copied());
        let known = line.take_while(|oid| !leaving(*oid)).count();
        out.truncate(known);
        out
    }
    /// Ancestors of `rel`, a table or an index (parent first).
    pub fn partition_ancestors(&self, rel: Oid) -> Vec<Oid> {
        let mut out = Vec::new();
        let mut cur = rel;
        while let Some(p) = self.partition_parent(cur) {
            if out.contains(&p) {
                break;
            }
            out.push(p);
            cur = p;
        }
        out
    }

    // ----------------------------------------------------------- constraints

    pub fn constraint(&self, oid: Oid) -> Option<&Constraint> {
        self.inner.data.constraints.get(&oid)
    }
    /// Constraints of a table (sorted by OID).
    pub fn constraints_of(&self, table: Oid) -> Vec<&Constraint> {
        self.inner
            .idx
            .constraints_by_table
            .get(&table)
            .map(|v| v.iter().filter_map(|o| self.constraint(*o)).collect())
            .unwrap_or_default()
    }
    /// Constraints of a domain (sorted by OID).
    pub fn domain_constraints(&self, domain: Oid) -> Vec<&Constraint> {
        self.inner
            .idx
            .constraints_by_domain
            .get(&domain)
            .map(|v| v.iter().filter_map(|o| self.constraint(*o)).collect())
            .unwrap_or_default()
    }
    pub fn trigger(&self, oid: Oid) -> Option<&Trigger> {
        self.inner.data.triggers.get(&oid)
    }
    pub fn all_triggers(&self) -> impl Iterator<Item = &Trigger> {
        self.inner.data.triggers.values()
    }
    /// Triggers of a relation in name order (the order PostgreSQL fires them in).
    pub fn triggers_of(&self, relation: Oid) -> impl Iterator<Item = &Trigger> {
        self.inner.idx.triggers_by_table.get(&relation).into_iter().flatten().filter_map(|o| self.trigger(*o))
    }
    pub fn trigger_by_name(&self, relation: Oid, name: &str) -> Option<&Trigger> {
        self.triggers_of(relation).find(|t| t.name == name)
    }
    /// `pg_class.relhastriggers`: user triggers, or the referential-integrity triggers a foreign key
    /// puts on both of its tables.
    pub fn has_triggers(&self, relation: Oid) -> bool {
        self.triggers_of(relation).next().is_some()
            || self.constraints_of(relation).iter().any(|c| c.kind == ConstraintKind::ForeignKey)
            || !self.foreign_keys_referencing(relation).is_empty()
    }
    /// FK constraints referencing `table`.
    pub fn foreign_keys_referencing(&self, table: Oid) -> Vec<&Constraint> {
        self.inner
            .idx
            .fks_referencing
            .get(&table)
            .map(|v| v.iter().filter_map(|o| self.constraint(*o)).collect())
            .unwrap_or_default()
    }
    /// The row of foreign key `key` for partition `ref_table` of the table it references.
    pub fn referenced_side_row(&self, key: Oid, ref_table: Oid) -> Option<&Constraint> {
        self.foreign_keys_referencing(ref_table).into_iter().filter(|c| c.referenced_side).find(|row| {
            let mut above = row.parent;
            // The chain is at most as deep as the partition tree.
            for _ in 0..=self.partition_ancestors(ref_table).len() {
                if above == key {
                    return true;
                }
                above = self.constraint(above).map_or(0, |c| c.parent);
            }
            false
        })
    }
    /// The table's primary key constraint.
    pub fn primary_key(&self, table: Oid) -> Option<&Constraint> {
        self.constraints_of(table).into_iter().find(|c| c.kind == ConstraintKind::PrimaryKey)
    }

    // ----------------------------------------------------------- types

    pub fn type_obj(&self, oid: Oid) -> Option<&TypeObj> {
        self.inner.data.types.get(&oid)
    }
    /// Whether `ty` is a domain, or built on one, that has a NOT NULL or CHECK constraint.
    pub fn is_constrained_domain(&self, mut ty: Oid) -> bool {
        // Domains nest a handful deep at most; the bound stops at a corrupt cycle.
        for _ in 0..64 {
            let Some(TypeDef::Domain { base, not_null, .. }) = self.type_obj(ty).map(|t| &t.def) else {
                return false;
            };
            if *not_null || !self.domain_constraints(ty).is_empty() {
                return true;
            }
            ty = base.oid;
        }
        false
    }
    /// Every user domain, oldest first.
    pub fn user_domains(&self) -> Vec<Oid> {
        let mut out: Vec<Oid> = self
            .inner
            .data
            .types
            .iter()
            .filter(|(_, t)| t.is_domain())
            .map(|(oid, _)| *oid)
            .collect();
        out.sort_unstable();
        out
    }
    /// The enum labels that got another name between `then` and this catalog, as (type, old name, new name), for
    /// values stored as `then` had them. A name may be among both the old and the new ones.
    pub fn labels_renamed_since(&self, then: &CatalogSnapshot) -> Vec<(Oid, String, String)> {
        let mut out = Vec::new();
        for (oid, before) in &then.inner.data.types {
            let (TypeDef::Enum { labels: before }, Some(TypeDef::Enum { labels: now })) =
                (&before.def, self.type_obj(*oid).map(|t| &t.def))
            else {
                continue;
            };
            for old in before {
                if let Some(new) = now.iter().find(|l| l.oid == old.oid && l.label != old.label) {
                    out.push((*oid, old.label.clone(), new.label.clone()));
                }
            }
        }
        out
    }
    pub fn user_type(&self, oid: Oid) -> Option<UserTypeRef> {
        self.inner.idx.user_types.get(&oid).copied()
    }
    /// User type by exact (namespace, typname).
    pub fn user_type_in_namespace(&self, namespace: Oid, typname: &str) -> Option<Oid> {
        self.inner.idx.type_by_name.get(&(namespace, typname.to_string())).copied()
    }

    // ----------------------------------------------------------- functions

    pub fn function(&self, oid: Oid) -> Option<&Function> {
        self.inner.data.functions.get(&oid)
    }
    /// Whether any user function is STABLE or IMMUTABLE, so reads with its caller's snapshot.
    pub fn has_non_volatile_functions(&self) -> bool {
        self.inner.data.functions.values().any(|f| f.volatility != crate::model::FuncVolatility::Volatile)
    }
    /// User functions named `name` in `namespace`.
    pub fn functions_in_namespace(&self, namespace: Oid, name: &str) -> Vec<&Function> {
        self.inner
            .idx
            .functions_by_name
            .get(&(namespace, name.to_string()))
            .map(|v| v.iter().filter_map(|o| self.function(*o)).collect())
            .unwrap_or_default()
    }

    // ----------------------------------------------------------- roles / databases

    pub fn role(&self, oid: Oid) -> Option<&Role> {
        self.inner.idx.roles.get(&oid)
    }
    pub fn role_by_name(&self, name: &str) -> Option<&Role> {
        self.inner.idx.role_by_name.get(name).and_then(|o| self.role(*o))
    }
    /// Role name or None (PG `pg_get_userbyid` prints `unknown (OID=n)` for missing roles).
    pub fn role_name(&self, oid: Oid) -> Option<&str> {
        self.role(oid).map(|r| r.name.as_str())
    }
    pub fn database(&self, oid: Oid) -> Option<&Database> {
        self.inner.idx.databases.get(&oid)
    }
    pub fn database_by_name(&self, name: &str) -> Option<&Database> {
        self.inner.idx.database_by_name.get(name).and_then(|o| self.database(*o))
    }

    // ----------------------------------------------------------- tablespaces

    pub fn tablespace(&self, oid: Oid) -> Option<&Tablespace> {
        self.inner.idx.tablespaces.get(&oid)
    }
    pub fn tablespace_by_name(&self, name: &str) -> Option<&Tablespace> {
        self.tablespaces().find(|t| t.name == name)
    }
    /// All tablespaces, by OID.
    pub fn tablespaces(&self) -> impl Iterator<Item = &Tablespace> + '_ {
        self.inner.idx.tablespaces.values()
    }
    /// PG `MyDatabaseTableSpace` of database `database`.
    pub fn default_tablespace_of(&self, database: Oid) -> Oid {
        self.database(database).map_or(crate::builtin::DEFAULT_TABLESPACE, |d| d.tablespace)
    }

    // ----------------------------------------------------------- descriptions

    /// Persisted description, falling back to the builtin description for objsubid 0.
    pub fn description(&self, key: &DescriptionKey) -> Option<&str> {
        self.inner
            .data
            .descriptions
            .get(key)
            .map(|s| s.as_str())
            .or_else(|| if key.objsubid == 0 { builtin::builtin_description(key.classoid, key.objoid) } else { None })
    }

    /// The object-level description of `objoid` in any catalog, as the one-argument `obj_description`
    /// reads it (`select description from pg_description where objoid = $1 and objsubid = 0`).
    /// Persisted rows come first; the builtin tables are the fallback.
    pub fn description_of_object(&self, objoid: Oid) -> Option<&str> {
        self.inner
            .data
            .descriptions
            .iter()
            .find(|(k, _)| k.objoid == objoid && k.objsubid == 0)
            .map(|(_, s)| s.as_str())
            .or_else(|| builtin::builtin_description_of_object(objoid))
    }
}
