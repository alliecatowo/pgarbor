//! Dependency graph DERIVED from the catalog model (the equivalent of `pg_depend` + `pg_shdepend`).
//! Lease CAT-23 (sonnet). PGArbor does NOT persist dependency rows: every edge is a function of the
//! stored objects, so rows can never go stale across branches, rollbacks or schema diffs, and
//! `pg_depend` (a virtual relation) is generated from the same function.
//! PG sources: `catalog/dependency.c` (`recordDependencyOn*`, deptype semantics),
//! `catalog/heap.c` (`heap_create_with_catalog`, `StoreAttrDefault`, `StoreRelCheck`),
//! `catalog/index.c` (`index_create`, `index_constraint_create`), `catalog/pg_constraint.c`
//! (`CreateConstraintEntry`), `commands/sequence.c` (`process_owned_by`), `catalog/pg_type.c`,
//! `catalog/pg_proc.c`, `commands/view.c`.
//!
//! ## Edge table (oracle-verified against PG 18.6 `pg_depend` for the objects listed)
//! "X -> Y (t)" means dependent X references Y with deptype t. `col(R,n)` = `ObjectAddress::column`.
//! Skip any edge whose REFERENCED object `is_pinned()` (builtin types, collations, languages,
//! opclasses ...) - PG records them as pinned and never reports them.
//!
//! | dependent | referenced | type |
//! |---|---|---|
//! | Relation R (table/view/matview/composite/sequence) | its namespace | Normal |
//! | rowtype `Type(R.rowtype)` | Relation R | Internal |
//! | typed table R (`of_type`) | the composite Type | Normal |
//! | array type of a rowtype / of a `TypeObj` | the element type | Internal |
//! | TypeObj (enum/domain) | its namespace | Normal |
//! | domain | base type (if not pinned) | Normal; default expr `depends_on` Normal |
//! | domain Constraint | the domain Type | Auto; its check expr `depends_on` Normal |
//! | column `col(R,n)` | its declared type OID, array types included (PG `atttypid`) | Normal |
//! | AttrDefault `{AttrDefault, default.oid}` | `col(R,n)` | Auto (plain default); Internal (generated column) |
//! | AttrDefault | every `expr.depends_on` entry | Normal |
//! | Sequence S with `owned_by = (R,n)`, `identity = false` (serial) | `col(R,n)` | Auto |
//! | Sequence S with `identity = true` | `col(R,n)` | Internal |
//! | Index I (not constraint-owned) | `col(T,k)` for each plain key column (incl. INCLUDE) | Auto; expression/predicate `depends_on` on columns of T -> `col` Auto, other objects Normal; an index with no column reference at all -> whole table T Auto |
//! | Index I with `constraint = Some(C)` | Constraint C | Internal (and NO edge to the table) |
//! | Constraint PK/UNIQUE/NOT NULL of table T | `col(T,k)` for each `columns` entry | Auto |
//! | Constraint CHECK of T | `col(T,k)` for each `columns` entry | Auto; PLUS each `check.depends_on` entry | Normal (so a column referenced by a CHECK has BOTH an Auto and a Normal edge - oracle `t_c_check`) |
//! | Constraint FOREIGN KEY of T | `col(T,k)` referencing columns | Auto; `col(RefT,j)` referenced columns | Normal; referenced index (`fk.ref_index`) | Normal |
//! | Constraint FOREIGN KEY (not a partition's copy) whose `RefT` is partitioned | every partition of `RefT`, at any depth | Normal (see `derive_referenced_partitions`; `contracts/amendments/fk-referenced-partitions.md`) |
//! | View/matview V | every `view.query.depends_on` entry | Normal |
//! | Function F | namespace; every argument/return/default type (non-pinned); `depends_on`; default exprs' `depends_on` | Normal |
//! Subtle (replicate): a Normal edge from a view to a COLUMN of a table is reported as "view v
//! depends on column a of table t"; a view over `SELECT *` lists every column used.
//!
//! ## Rules the planner (`drop.rs`) applies (documented here because they define the types)
//! - Auto: dependent is dropped silently with the referenced object (any deptype Auto/Internal edge
//!   on a dependent makes it "silent" even if it also has a Normal edge).
//! - Internal: dependent is part of the referenced object's implementation: dropped with it
//!   silently; dropping the dependent ALONE is refused (`errors::required_by`).
//! - Normal: RESTRICT refuses; CASCADE drops the dependent and reports it.
//!
//! ## Shared (role) dependencies - PG `pg_shdepend`
//! [`role_dependencies`]: for DROP ROLE / REASSIGN OWNED / DROP OWNED: every object whose
//! `owner` is the role (kind `Owner`), and every object whose ACL (or column ACL) mentions the role
//! as grantee or grantor (kind `Acl`).
use crate::env::CatalogEnv;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use std::collections::HashMap;

/// One dependency edge (a `pg_depend` row).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepEntry {
    pub dependent: ObjectAddress,
    pub referenced: ObjectAddress,
    pub deptype: DepType,
}

/// All edges of one snapshot with both directions indexed.
// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct DepGraph {
    pub(crate) entries: Vec<DepEntry>,
    /// referenced address (exact, including `sub_id`) -> indexes into `entries`.
    pub(crate) by_referenced: HashMap<ObjectAddress, Vec<usize>>,
    /// dependent address (exact) -> indexes into `entries`.
    pub(crate) by_dependent: HashMap<ObjectAddress, Vec<usize>>,
}

impl DepGraph {
    /// Derive every edge from `snapshot` (edge table above). Deterministic order: sorted by
    /// (dependent, referenced, deptype) so `pg_depend` output is stable.
    // CONTRACT
    pub fn build(snapshot: &CatalogSnapshot) -> Result<DepGraph> {
        let mut entries = DepGraph::derived(snapshot)?.entries;
        if let Some(edits) = snapshot.depend_edits() {
            entries.retain(|e| !edits.removed.contains(&shown_row(snapshot, e)));
            entries.extend(edits.added.iter().filter_map(|row| entry_of(snapshot, row)));
        }
        Ok(DepGraph::from_entries(entries))
    }

    /// The edges that the objects make, without what writes to `pg_depend` changed.
    pub(crate) fn derived(snapshot: &CatalogSnapshot) -> Result<DepGraph> {
        let mut out: Vec<DepEntry> = Vec::new();
        let data = snapshot.data();
        for r in data.relations.values() {
            derive_relation(snapshot, r, &mut out);
        }
        for s in data.sequences.values() {
            derive_sequence(s, &mut out);
        }
        for i in data.indexes.values() {
            derive_index(i, &mut out);
        }
        for c in data.constraints.values() {
            derive_constraint(c, &mut out);
        }
        derive_referenced_partitions(data, &mut out);
        for t in data.types.values() {
            derive_type(snapshot, t, &mut out);
        }
        for f in data.functions.values() {
            derive_function(f, &mut out);
        }
        for t in data.triggers.values() {
            let addr = ObjectAddress::new(ObjClass::Trigger, t.oid);
            derive_trigger(t, addr, &mut out);
        }
        for e in data.ext.values() {
            derive_ext(snapshot, e, &mut out);
        }
        derive_languages(snapshot, &mut out);
        Ok(DepGraph::from_entries(out))
    }

    /// Build from an explicit edge list (tests, and `build` after deriving).
    pub fn from_entries(mut entries: Vec<DepEntry>) -> DepGraph {
        entries.sort_by(|a, b| {
            (a.dependent, a.referenced, a.deptype.as_char()).cmp(&(b.dependent, b.referenced, b.deptype.as_char()))
        });
        entries.dedup();
        let mut by_referenced: HashMap<ObjectAddress, Vec<usize>> = HashMap::new();
        let mut by_dependent: HashMap<ObjectAddress, Vec<usize>> = HashMap::new();
        for (i, e) in entries.iter().enumerate() {
            by_referenced.entry(e.referenced).or_default().push(i);
            by_dependent.entry(e.dependent).or_default().push(i);
        }
        DepGraph { entries, by_referenced, by_dependent }
    }

    /// Every edge.
    pub fn entries(&self) -> &[DepEntry] {
        &self.entries
    }

    /// Edges whose REFERENCED side is exactly `addr` (same `sub_id`).
    pub fn dependents_of(&self, addr: &ObjectAddress) -> Vec<&DepEntry> {
        self.by_referenced.get(addr).map(|v| v.iter().map(|i| &self.entries[*i]).collect()).unwrap_or_default()
    }

    /// Edges whose DEPENDENT side is exactly `addr`.
    pub fn references_of(&self, addr: &ObjectAddress) -> Vec<&DepEntry> {
        self.by_dependent.get(addr).map(|v| v.iter().map(|i| &self.entries[*i]).collect()).unwrap_or_default()
    }

    /// Edges referencing the WHOLE object `addr.whole()` or any column of it (what dropping the
    /// object must consider): for a relation or a sequence also `col(R,n)` references.
    pub fn dependents_of_object_and_columns(&self, snapshot: &CatalogSnapshot, addr: &ObjectAddress) -> Vec<&DepEntry> {
        let mut out = self.dependents_of(&addr.whole());
        if addr.class == ObjClass::Relation && addr.sub_id == 0 {
            let columns: Vec<i16> = match snapshot.relation(addr.oid) {
                Some(r) => r.columns.iter().map(|c| c.attnum).collect(),
                None if snapshot.sequence(addr.oid).is_some() => (1..).take(crate::ddl::seclabel::SEQUENCE_COLUMNS.len()).collect(),
                None => Vec::new(),
            };
            for attnum in columns {
                out.extend(self.dependents_of(&ObjectAddress::column(addr.oid, attnum)));
            }
        }
        out
    }
}

impl CatalogSnapshot {
    /// What writes to `pg_depend` and `pg_shdepend` changed, if there were any.
    pub fn depend_edits(&self) -> Option<&DependEdits> {
        self.data().ext.values().find_map(|o| match o {
            ExtObject::DependEdits(e) => Some(e),
            _ => None,
        })
    }

    /// Whether the `pg_depend` row by which `dependent` needs `referenced` was deleted.
    pub(crate) fn dependency_removed(&self, dependent: ObjectAddress, referenced: ObjectAddress) -> bool {
        self.depend_edits().is_some_and(|edits| {
            let entry = DepEntry { dependent, referenced, deptype: DepType::Normal };
            edits.removed.contains(&shown_row(self, &entry))
        })
    }
}

/// The `pg_depend` row of an edge. PG records what the query of a view reads on its `_RETURN` rule, whose OID
/// is the view's OID here; the namespace and access method of the view stay on the relation.
pub(crate) fn shown_row(snapshot: &CatalogSnapshot, e: &DepEntry) -> DependRow {
    let rule_of_view = e.dependent.class == ObjClass::Relation
        && e.dependent.sub_id == 0
        && e.deptype == DepType::Normal
        && !matches!(e.referenced.class, ObjClass::Namespace | ObjClass::AccessMethod)
        && snapshot.relation(e.dependent.oid).is_some_and(|r| r.view.is_some());
    let (classid, objsubid) = match rule_of_view {
        true => (class_oid::PG_REWRITE, 0),
        false => (e.dependent.class.classid(), e.dependent.sub_id),
    };
    DependRow {
        classid,
        objid: e.dependent.oid,
        objsubid,
        refclassid: e.referenced.class.classid(),
        refobjid: e.referenced.oid,
        refobjsubid: e.referenced.sub_id,
        deptype: e.deptype.as_char(),
    }
}

/// The edge of a `pg_depend` row that was inserted, unless it names no kind of object known here.
fn entry_of(snapshot: &CatalogSnapshot, row: &DependRow) -> Option<DepEntry> {
    let view = |oid| snapshot.relation(oid).is_some_and(|r| r.view.is_some());
    let class = match row.classid {
        class_oid::PG_REWRITE if view(row.objid) => ObjClass::Relation,
        other => ObjClass::from_classid(other)?,
    };
    let dependent = ObjectAddress { class, oid: row.objid, sub_id: row.objsubid };
    let referenced = ObjectAddress { class: ObjClass::from_classid(row.refclassid)?, oid: row.refobjid, sub_id: row.refobjsubid };
    let deptype = dep_type(row.deptype)?;
    (dependent != referenced).then_some(DepEntry { dependent, referenced, deptype })
}

/// The `DepType` of a `deptype` character.
pub(crate) fn dep_type(c: u8) -> Option<DepType> {
    use DepType::{Auto, AutoExtension, Extension, Internal, Normal, PartitionPri, PartitionSec};
    [Normal, Auto, Internal, PartitionPri, PartitionSec, Extension, AutoExtension].into_iter().find(|t| t.as_char() == c)
}

/// What kind of shared (role) dependency.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedDepKind {
    /// The role owns the object (`pg_shdepend` 'o').
    Owner,
    /// The role appears in the object's ACL as grantee or grantor ('a').
    Acl,
}

/// One shared dependency of a role.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedDep {
    pub object: ObjectAddress,
    pub kind: SharedDepKind,
}

/// Objects owned by / granting-or-granted-to `role`, sorted by (class, oid, sub_id) with owner deps
/// first. Includes schemas, relations (not their indexes: PG tracks indexes via the table? it does
/// track each), sequences, types, functions, databases. Used by DROP ROLE (2BP01 detail lines
/// `owner of table t`, `privileges for schema s`), REASSIGN OWNED, DROP OWNED.
// CONTRACT
pub fn role_dependencies(snapshot: &CatalogSnapshot, role: Oid) -> Result<Vec<SharedDep>> {
    let mut out: Vec<SharedDep> = Vec::new();
    let data = snapshot.data();

    let mut note = |addr: ObjectAddress, owner: Option<Oid>, acl: Option<&Acl>| {
        // Built-in objects start out owned and granted by the bootstrap superuser, which pg_shdepend
        // does not record. A later ALTER OWNER or GRANT naming another role is recorded.
        if addr.is_pinned() && role == crate::builtin::BOOTSTRAP_SUPERUSER {
            return;
        }
        if owner == Some(role) {
            out.push(SharedDep { object: addr, kind: SharedDepKind::Owner });
        }
        // PG never records an ACL dependency for the owner itself (pg_shdepend.c).
        if owner != Some(role)
            && let Some(acl) = acl
                && acl.iter().any(|a| a.grantee == role || a.grantor == role) {
                    out.push(SharedDep { object: addr, kind: SharedDepKind::Acl });
                }
    };

    for n in snapshot.namespaces() {
        note(ObjectAddress::namespace(n.oid), Some(n.owner), n.acl.as_ref());
    }
    for r in data.relations.values() {
        // A composite type's relation has no owner row: PG's heap_create_with_catalog skips
        // recordDependencyOnOwner for RELKIND_COMPOSITE_TYPE, and the type row carries the owner.
        if r.kind == RelKind::CompositeType {
            note(ObjectAddress::type_(r.rowtype), Some(r.owner), None);
        } else {
            note(ObjectAddress::relation(r.oid), Some(r.owner), r.acl.as_ref());
        }
        if role != r.owner {
            for (attnum, acl) in r.column_acls() {
                note(ObjectAddress::column(r.oid, attnum), None, Some(acl));
            }
            if let Some(toast) = &r.toast {
                note(ObjectAddress::relation(toast.table), None, toast.acl.as_ref());
                for (attnum, acl) in &toast.column_acls {
                    note(ObjectAddress::column(toast.table, *attnum), None, Some(acl));
                }
            }
        }
    }
    // Indexes get no shared dependency: PG creates them with heap_create, which skips
    // recordDependencyOnOwner (only heap_create_with_catalog records it), so pg_shdepend has no owner
    // row for them. The index is dropped with its table or constraint instead.
    for s in data.sequences.values() {
        note(ObjectAddress::relation(s.oid), Some(s.owner), s.acl.as_ref());
        if role != s.owner {
            for (&attnum, acl) in &s.column_acls {
                note(ObjectAddress::column(s.oid, attnum), None, Some(acl));
            }
        }
    }
    for t in data.types.values() {
        // A multirange is a dependent type (PG `TypeCreate`: isDependentType), so it has no owner row.
        let owner = (!matches!(t.def, TypeDef::Multirange { .. })).then_some(t.owner);
        note(ObjectAddress::type_(t.oid), owner, t.acl.as_ref());
    }
    for f in data.functions.values() {
        note(ObjectAddress::proc(f.oid), Some(f.owner), f.acl.as_ref());
    }
    for obj in data.ext.values() {
        let (class, oid, owner, acl) = match obj {
            ExtObject::Operator(o) => (ObjClass::Operator, o.oid, o.owner, None),
            ExtObject::OpFamily(f) => (ObjClass::OpFamily, f.oid, f.owner, None),
            ExtObject::OpClass(c) => (ObjClass::OpClass, c.oid, c.owner, None),
            ExtObject::Conversion(c) => (ObjClass::Conversion, c.oid, c.owner, None),
            ExtObject::Collation(c) => (ObjClass::Collation, c.oid, c.owner, None),
            ExtObject::Extension(e) => (ObjClass::Extension, e.oid, e.owner, None),
            ExtObject::TsConfig(c) => (ObjClass::TsConfig, c.oid, c.owner, None),
            ExtObject::Statistic(s) => (ObjClass::Statistic, s.oid, s.owner, None),
            ExtObject::TsDict(d) => (ObjClass::TsDictionary, d.oid, d.owner, None),
            ExtObject::Language(l) => (ObjClass::Language, l.oid, l.owner, l.acl.as_ref()),
            ExtObject::TsParser(_) | ExtObject::TsTemplate(_) => continue,
            ExtObject::BuiltinRoutineAcl(a) => {
                note(ObjectAddress::proc(a.oid), None, a.acl.as_ref());
                continue;
            }
            ExtObject::BuiltinRelationAcl(a) => {
                note(ObjectAddress::relation(a.oid), None, a.acl.as_ref());
                for (attnum, acl) in &a.columns {
                    note(ObjectAddress::column(a.oid, *attnum), None, Some(acl));
                }
                continue;
            }
            ExtObject::BuiltinObjectAcl(a) => {
                note(ObjectAddress::new(a.class, a.oid), None, Some(&a.acl));
                continue;
            }
            ExtObject::BuiltinSchemaAcl(a) => {
                note(ObjectAddress::namespace(a.oid), None, Some(&a.acl));
                continue;
            }
            ExtObject::TypeAcl(a) => {
                // The owner of a row type is recorded for its relation.
                if snapshot.type_owner_acl(a.oid).is_some_and(|(owner, _)| owner != role) {
                    note(ObjectAddress::type_(a.oid), None, Some(&a.acl));
                }
                continue;
            }
            ExtObject::EventTrigger(t) => (ObjClass::EventTrigger, t.oid, t.owner, None),
            ExtObject::Publication(p) => (ObjClass::Publication, p.oid, p.owner, None),
            ExtObject::ForeignDataWrapper(w) => (ObjClass::ForeignDataWrapper, w.oid, w.owner, w.acl.as_ref()),
            ExtObject::ForeignServer(s) => (ObjClass::ForeignServer, s.oid, s.owner, s.acl.as_ref()),
            // The mapping of PUBLIC (user 0) belongs to no role.
            ExtObject::UserMapping(m) if m.user == 0 => continue,
            ExtObject::UserMapping(m) => (ObjClass::UserMapping, m.oid, m.user, None),
            ExtObject::DroppedBuiltin(_) | ExtObject::DependEdits(_) | ExtObject::BuiltinOperatorLink(_) => continue,
            // Still the bootstrap superuser's unless ALTER OWNER changed it.
            ExtObject::BuiltinNamed(b) if b.owner == crate::builtin::BOOTSTRAP_SUPERUSER => continue,
            ExtObject::BuiltinNamed(b) => {
                let class = if b.family { ObjClass::OpFamily } else { ObjClass::OpClass };
                (class, b.oid, b.owner, None)
            }
            // No owner column: PG looks at the types, the functions or the pg_proc row instead.
            ExtObject::Aggregate(_) | ExtObject::Cast(_) | ExtObject::Transform(_) | ExtObject::AccessMethod(_)
            | ExtObject::RoleSetting(_) => continue,
            ExtObject::PublicationRel(_) | ExtObject::PublicationSchema(_) => continue,
            ExtObject::Subscription(s) => (ObjClass::Subscription, s.oid, s.owner, None),
            // `drop_role` words these lines itself.
            ExtObject::DefaultAcl(_) => continue,
        };
        note(ObjectAddress::new(class, oid), Some(owner), acl);
    }
    for d in data.databases.values() {
        note(ObjectAddress::new(ObjClass::Database, d.oid), Some(d.owner), d.acl.as_ref());
    }
    for t in data.tablespaces.values() {
        note(ObjectAddress::new(ObjClass::Tablespace, t.oid), Some(t.owner), t.acl.as_ref());
    }
    for p in data.parameter_acls.values() {
        note(ObjectAddress::new(ObjClass::ParameterAcl, p.oid), None, Some(&p.acl));
    }

    if let Some(edits) = snapshot.depend_edits() {
        let kind = |c| match c {
            b'o' => Some(SharedDepKind::Owner),
            b'a' => Some(SharedDepKind::Acl),
            _ => None,
        };
        out.retain(|d| {
            !edits.shared_removed.iter().any(|r| {
                (r.refclassid, r.refobjid, r.classid, r.objid) == (class_oid::PG_AUTHID, role, d.object.class.classid(), d.object.oid)
                    && kind(r.deptype) == Some(d.kind)
                    && (d.kind == SharedDepKind::Owner || r.objsubid == d.object.sub_id)
            })
        });
        for r in edits.shared_added.iter().filter(|r| (r.refclassid, r.refobjid) == (class_oid::PG_AUTHID, role)) {
            if let (Some(class), Some(kind)) = (ObjClass::from_classid(r.classid), kind(r.deptype)) {
                out.push(SharedDep { object: ObjectAddress { class, oid: r.objid, sub_id: r.objsubid }, kind });
            }
        }
    }
    out.sort_by_key(|d| (d.kind != SharedDepKind::Owner, d.object));
    out.dedup();
    Ok(out)
}

#[path = "depend_derive.rs"]
mod depend_derive;
use depend_derive::{
    derive_constraint, derive_ext, derive_function, derive_index, derive_languages,
    derive_referenced_partitions, derive_relation, derive_sequence, derive_trigger, derive_type,
};

/// `pg_depend` virtual rows are produced from `DepGraph::build`; this helper maps a deptype to the
/// letter PG prints.
pub fn deptype_char(t: DepType) -> char {
    t.as_char() as char
}

/// Convenience: build the graph for the env's snapshot.
pub fn graph_for(env: &CatalogEnv) -> Result<DepGraph> {
    DepGraph::build(env.snapshot())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_entries_indexes_both_directions() {
        let t = ObjectAddress::relation(16384);
        let c = ObjectAddress::column(16384, 1);
        let idx = ObjectAddress::relation(16385);
        let g = DepGraph::from_entries(vec![
            DepEntry { dependent: idx, referenced: c, deptype: DepType::Auto },
            DepEntry { dependent: c, referenced: t, deptype: DepType::Auto },
            DepEntry { dependent: idx, referenced: c, deptype: DepType::Auto },
        ]);
        assert_eq!(g.entries().len(), 2);
        assert_eq!(g.dependents_of(&c).len(), 1);
        assert_eq!(g.references_of(&idx).len(), 1);
        assert_eq!(deptype_char(DepType::Internal), 'i');
    }
}

#[cfg(test)]
#[path = "depend_tests.rs"]
mod derive_tests;
