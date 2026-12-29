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
use crate::data::CatalogData;
use std::collections::{HashMap, HashSet};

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
    use DepType::*;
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
            ExtObject::DroppedBuiltin(_) | ExtObject::DependEdits(_) => continue,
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

// ------------------------------------------------------------------------------------------------
// Derivation helpers
// ------------------------------------------------------------------------------------------------

/// Record `dependent -> referenced (deptype)` unless the referenced object is pinned or the edge is
/// a self-reference.
fn push(out: &mut Vec<DepEntry>, dependent: ObjectAddress, referenced: ObjectAddress, deptype: DepType) {
    let text_only = referenced == ObjectAddress::type_in_text(referenced.oid);
    if referenced.is_pinned() || dependent == referenced || text_only {
        return;
    }
    out.push(DepEntry { dependent, referenced, deptype });
}


/// Every `depends_on` entry of `expr` as a Normal edge from `dependent`.
fn push_expr_normal(out: &mut Vec<DepEntry>, dependent: ObjectAddress, expr: &StoredExpr) {
    for d in &expr.depends_on {
        push(out, dependent, *d, DepType::Normal);
    }
}

fn derive_relation(snapshot: &CatalogSnapshot, r: &Relation, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::relation(r.oid);
    push(out, me, ObjectAddress::namespace(r.namespace), DepType::Normal);
    if let Some(f) = &r.foreign {
        push(out, me, ObjectAddress::new(ObjClass::ForeignServer, f.server), DepType::Normal);
    }

    if r.rowtype != 0 && r.kind.has_rowtype() {
        let rt = ObjectAddress::type_(r.rowtype);
        push(out, rt, me, DepType::Internal);
        if r.array_type != 0 {
            push(out, ObjectAddress::type_(r.array_type), rt, DepType::Internal);
        }
    }

    for c in &r.columns {
        if c.dropped {
            continue;
        }
        let col = ObjectAddress::column(r.oid, c.attnum);
        if c.type_id.oid != 0 {
            push(out, col, ObjectAddress::type_(c.type_id.oid), DepType::Normal);
        }
        if c.collation != 0 && snapshot.user_collation(c.collation).is_some() {
            push(out, col, ObjectAddress::new(ObjClass::Collation, c.collation), DepType::Normal);
        }
        if let Some(def) = &c.default {
            let ad = ObjectAddress::new(ObjClass::AttrDefault, def.oid);
            let t = if c.generated.is_some() { DepType::Internal } else { DepType::Auto };
            push(out, ad, col, t);
            push_expr_normal(out, ad, &def.expr);
        }
        // A partition shares the identity sequence of its partitioned table, which alone owns it.
        if let Some(id) = c.identity.as_ref().filter(|_| r.partition_of.is_none()) {
            push(out, ObjectAddress::relation(id.sequence), col, DepType::Internal);
        }
    }

    if let Some(v) = &r.view {
        // PG records no dependency for the type of a column reference: a view selecting a column of
        // type `t` reaches `t` through that column, which is what DROP TYPE CASCADE reports.
        let through_column = |ty: Oid| {
            v.query.depends_on.iter().filter(|d| d.class == ObjClass::Relation && d.sub_id != 0).any(|d| {
                let column = snapshot.relation(d.oid).and_then(|t| t.columns.iter().find(|c| i32::from(c.attnum) == d.sub_id));
                column.is_some_and(|c| c.type_id.oid == ty)
            })
        };
        // PG `eliminate_duplicate_dependencies`: a whole-table reference gives way to the column references of
        // the same table (a view over `select *` depends on each column, not on the table).
        let whole_covered = |d: &crate::model::ObjectAddress| {
            d.class == ObjClass::Relation
                && d.sub_id == 0
                && v.query.depends_on.iter().any(|x| x.class == ObjClass::Relation && x.oid == d.oid && x.sub_id != 0)
        };
        for d in v.query.depends_on.iter().filter(|d| !(d.class == ObjClass::Type && through_column(d.oid)) && !whole_covered(d)) {
            push(out, me, *d, DepType::Normal);
        }
    }

    // A user rule goes with its relation; everything else its condition and actions name blocks DROP.
    for rule in &r.rules {
        let addr = ObjectAddress::new(ObjClass::Rewrite, rule.oid);
        push(out, addr, me, DepType::Auto);
        for d in rule.depends_on.iter().filter(|d| !(d.class == ObjClass::Relation && d.oid == r.oid && d.sub_id == 0)) {
            push(out, addr, *d, DepType::Normal);
        }
    }

    // PG `CreatePolicy`: a policy goes with its table; what its expressions name (the table's own
    // columns included) blocks DROP, or takes the policy along under CASCADE.
    for policy in &r.policies {
        let addr = ObjectAddress::new(ObjClass::Policy, policy.oid);
        push(out, addr, me, DepType::Auto);
        for e in [&policy.using, &policy.with_check].into_iter().flatten() {
            for d in e.depends_on.iter().filter(|d| !(d.class == ObjClass::Relation && d.oid == r.oid && d.sub_id == 0)) {
                // PG `eliminate_duplicate_dependencies`: a column of an object stands for the whole of it.
                let covered = d.class == ObjClass::Relation
                    && d.sub_id == 0
                    && e.depends_on.iter().any(|c| c.class == d.class && c.oid == d.oid && c.sub_id != 0);
                if !covered {
                    push(out, addr, *d, DepType::Normal);
                }
            }
        }
    }

    // Inheritance (amendment pgarbor-catalog-09): a child depends on each parent, AUTO for a
    // partition (dropped silently with its parent), NORMAL for regular inheritance.
    let partition_parent = r.partition_of.as_ref().map(|(p, _)| *p);
    for p in &r.inherits {
        let t = if Some(*p) == partition_parent { DepType::Auto } else { DepType::Normal };
        push(out, me, ObjectAddress::relation(*p), t);
    }
    if let Some(p) = partition_parent
        && !r.inherits.contains(&p) {
            push(out, me, ObjectAddress::relation(p), DepType::Auto);
        }
    if r.access_method != 0 {
        let am = ObjectAddress::new(ObjClass::AccessMethod, r.access_method);
        push(out, ObjectAddress::relation(r.oid), am, DepType::Normal);
    }
    if let Some(t) = r.of_type {
        push(out, me, ObjectAddress::new(ObjClass::Type, t), DepType::Normal);
    }
    if let Some(k) = &r.partition_key {
        // PG `StorePartitionKey`: the key's collations and operator classes; builtin ones are pinned.
        for c in k.collations.iter().chain(&k.expr_collations).filter(|c| **c != 0) {
            push(out, me, ObjectAddress::new(ObjClass::Collation, *c), DepType::Normal);
        }
        for c in k.opclasses.iter().filter(|c| **c != 0) {
            push(out, me, ObjectAddress::new(ObjClass::OpClass, *c), DepType::Normal);
        }
        for e in &k.exprs {
            for d in e.depends_on.iter().filter(|d| !(d.class == ObjClass::Relation && d.oid == r.oid)) {
                push(out, me, *d, DepType::Normal);
            }
        }
        // The key's columns are internal parts of the table: whatever would drop one (a cascaded
        // type, say) drops the whole table.
        let in_exprs = k.exprs.iter().flat_map(|e| &e.depends_on);
        let in_exprs = in_exprs.filter(|d| d.class == ObjClass::Relation && d.oid == r.oid).map(|d| d.sub_id);
        for sub_id in k.columns.iter().map(|c| i32::from(*c)).chain(in_exprs).filter(|c| *c > 0) {
            let column = ObjectAddress { class: ObjClass::Relation, oid: r.oid, sub_id };
            push(out, column, ObjectAddress::relation(r.oid), DepType::Internal);
        }
    }
}

fn derive_sequence(s: &Sequence, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::relation(s.oid);
    push(out, me, ObjectAddress::namespace(s.namespace), DepType::Normal);
    if let Some((rel, attnum)) = s.owned_by {
        let t = if s.identity { DepType::Internal } else { DepType::Auto };
        push(out, me, ObjectAddress::column(rel, attnum), t);
    }
}

fn derive_index(i: &Index, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::relation(i.oid);
    // A partition of a partitioned index goes and stays with its parent index and its table.
    if i.parent != 0 {
        push(out, me, ObjectAddress::relation(i.parent), DepType::PartitionPri);
        push(out, me, ObjectAddress::relation(i.table), DepType::PartitionSec);
    }
    if let Some(c) = i.constraint {
        push(out, me, ObjectAddress::constraint(c), DepType::Internal);
    }
    // The constraint holds the columns of its index (PG `index_create`). `has_simple_col`: a plain key
    // column, not a column that only an expression mentions (PG `have_simple_col`).
    let mut has_simple_col = i.constraint.is_some();
    // Expression dependency: anything on the index's own table is Auto, the rest Normal.
    let expr_dep = |out: &mut Vec<DepEntry>, d: &ObjectAddress| {
        if d.class == ObjClass::Relation && d.oid == i.table {
            push(out, me, *d, DepType::Auto);
        } else {
            push(out, me, *d, DepType::Normal);
        }
    };
    for k in &i.keys {
        // User collations / operator classes of the key (amendment pgarbor-catalog-09); builtin
        // ones are pinned and skipped by `push`.
        if k.collation != 0 {
            push(out, me, ObjectAddress::new(ObjClass::Collation, k.collation), DepType::Normal);
        }
        if k.opclass != 0 {
            push(out, me, ObjectAddress::new(ObjClass::OpClass, k.opclass), DepType::Normal);
        }
        if let Some(att) = k.column.filter(|_| i.constraint.is_none()) {
            has_simple_col = true;
            push(out, me, ObjectAddress::column(i.table, att), DepType::Auto);
        }
        if let Some(e) = &k.expr {
            for d in &e.depends_on {
                expr_dep(out, d);
            }
        }
    }
    if let Some(p) = &i.predicate {
        for d in &p.depends_on {
            expr_dep(out, d);
        }
    }
    // A constraint's `conkey` lists only key columns, but its INCLUDE columns take it along too
    // (PG `CreateConstraintEntry` records every index attribute).
    if let Some(c) = i.constraint {
        for att in i.include_columns().iter().filter_map(|k| k.column) {
            push(out, ObjectAddress::constraint(c), ObjectAddress::column(i.table, att), DepType::Auto);
        }
    }
    // An index with no plain key column depends on its whole table too, even when its expressions
    // name columns of it (PG `index_create`: `if (!have_simple_col)`).
    if !has_simple_col {
        push(out, me, ObjectAddress::relation(i.table), DepType::Auto);
    }
}

/// PG `CreateTriggerFiringOn`: function (normal), table and FROM table (auto), the constraint row of a
/// constraint trigger (internal, constraint on trigger), partition links, UPDATE OF and WHEN columns.
fn derive_trigger(t: &Trigger, me: ObjectAddress, out: &mut Vec<DepEntry>) {
    let table = ObjectAddress::relation(t.relation);
    push(out, me, ObjectAddress::proc(t.function), DepType::Normal);
    push(out, me, table, DepType::Auto);
    if t.constraint_relation != 0 {
        push(out, me, ObjectAddress::relation(t.constraint_relation), DepType::Auto);
    }
    if t.constraint != 0 {
        push(out, ObjectAddress::constraint(t.constraint), me, DepType::Internal);
    }
    if t.parent != 0 {
        push(out, me, ObjectAddress::new(ObjClass::Trigger, t.parent), DepType::PartitionPri);
        push(out, me, table, DepType::PartitionSec);
    }
    for c in &t.columns {
        push(out, me, ObjectAddress::column(t.relation, *c), DepType::Normal);
    }
    if let Some(w) = &t.when {
        push_expr_normal(out, me, w);
    }
}

fn derive_constraint(c: &Constraint, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::constraint(c.oid);
    if c.parent != 0 && !c.is_domain_constraint() && c.index != 0 && c.fk.is_none() {
        push(out, me, ObjectAddress::constraint(c.parent), DepType::PartitionPri);
        push(out, me, ObjectAddress::relation(c.table), DepType::PartitionSec);
    }
    // A row for a partition of the referenced table is part of the row above it (PG `addFkConstraint`).
    if c.referenced_side {
        push(out, me, ObjectAddress::constraint(c.parent), DepType::Internal);
        if let Some(fk) = c.fk.as_ref() {
            for k in &fk.ref_columns {
                push(out, me, ObjectAddress::column(fk.ref_table, *k), DepType::Normal);
            }
            push(out, me, ObjectAddress::relation(fk.ref_index), DepType::Normal);
        }
        return;
    }
    // A derived foreign key lives and dies with the one it comes from.
    let derived_fk = c.parent != 0 && c.fk.is_some();
    if derived_fk {
        push(out, me, ObjectAddress::constraint(c.parent), DepType::PartitionPri);
        push(out, me, ObjectAddress::relation(c.table), DepType::PartitionSec);
    }
    if c.is_domain_constraint() {
        push(out, me, ObjectAddress::type_(c.domain), DepType::Auto);
        if let Some(e) = &c.check {
            push_expr_normal(out, me, e);
        }
        return;
    }
    if c.table == 0 {
        return;
    }
    if c.columns.is_empty() {
        // CreateConstraintEntry: no conkey -> the constraint hangs off the whole table.
        push(out, me, ObjectAddress::relation(c.table), DepType::Auto);
    }
    for k in &c.columns {
        push(out, me, ObjectAddress::column(c.table, *k), DepType::Auto);
    }
    match c.kind {
        ConstraintKind::Check => {
            if let Some(e) = &c.check {
                push_expr_normal(out, me, e);
            }
        }
        ConstraintKind::ForeignKey => {
            if let Some(fk) = c.fk.as_ref().filter(|_| !derived_fk) {
                for k in &fk.ref_columns {
                    push(out, me, ObjectAddress::column(fk.ref_table, *k), DepType::Normal);
                }
                if fk.ref_columns.is_empty() {
                    push(out, me, ObjectAddress::relation(fk.ref_table), DepType::Normal);
                }
                if fk.ref_index != 0 {
                    push(out, me, ObjectAddress::relation(fk.ref_index), DepType::Normal);
                }
            }
        }
        _ => {}
    }
}

/// A foreign key that references a partitioned table depends on every partition below it, as PG records
/// the constraint's dependency on each partition its rows can point into (PG `addFkRecurseReferenced`).
/// PGArbor keeps one row per foreign key, so these edges stand in for the per-partition rows; see
/// `contracts/amendments/fk-referenced-partitions.md`.
fn derive_referenced_partitions(data: &CatalogData, out: &mut Vec<DepEntry>) {
    let mut children: HashMap<Oid, Vec<Oid>> = HashMap::new();
    for r in data.relations.values() {
        if let Some((parent, _)) = &r.partition_of {
            children.entry(*parent).or_default().push(r.oid);
        }
    }
    for c in data.constraints.values() {
        let Some(fk) = c.fk.as_ref() else { continue };
        // The copies on partitions of a referencing table are not the constraint the user wrote.
        if c.parent != 0 || !matches!(c.kind, ConstraintKind::ForeignKey) {
            continue;
        }
        let me = ObjectAddress::constraint(c.oid);
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut todo = vec![fk.ref_table];
        while let Some(t) = todo.pop() {
            for &p in children.get(&t).map(Vec::as_slice).unwrap_or(&[]) {
                if seen.insert(p) {
                    push(out, me, ObjectAddress::relation(p), DepType::Normal);
                    todo.push(p);
                }
            }
        }
    }
}

fn derive_type(snapshot: &CatalogSnapshot, t: &TypeObj, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::type_(t.oid);
    push(out, me, ObjectAddress::namespace(t.namespace), DepType::Normal);
    if t.array_type != 0 {
        push(out, ObjectAddress::type_(t.array_type), me, DepType::Internal);
    }
    if let TypeDef::Domain { base, default, collation, .. } = &t.def {
        push(out, me, ObjectAddress::type_(base.oid), DepType::Normal);
        if *collation != 0 && snapshot.user_collation(*collation).is_some() {
            push(out, me, ObjectAddress::new(ObjClass::Collation, *collation), DepType::Normal);
        }
        if let Some(d) = default {
            push_expr_normal(out, me, d);
        }
        // A domain writes, sends and analyzes with its base type's functions.
        if let Some(b) = crate::vrel::pg_type::base_of_domain(snapshot, base.oid) {
            for f in [b.output, b.send, b.analyze] {
                if f != 0 {
                    push(out, me, ObjectAddress::proc(f), DepType::Normal);
                }
            }
        }
    }
    match &t.def {
        TypeDef::Range(r) => {
            push(out, me, ObjectAddress::type_(r.subtype), DepType::Normal);
            push(out, me, ObjectAddress::new(ObjClass::OpClass, r.opclass), DepType::Normal);
            if r.collation != 0 {
                push(out, me, ObjectAddress::new(ObjClass::Collation, r.collation), DepType::Normal);
            }
            for f in [r.canonical, r.subdiff] {
                if f != 0 {
                    push(out, me, ObjectAddress::proc(f), DepType::Normal);
                }
            }
            push_constructors(out, me, &r.constructors);
        }
        TypeDef::Multirange { range, constructors } => {
            push(out, me, ObjectAddress::type_(*range), DepType::Internal);
            push_constructors(out, me, constructors);
        }
        TypeDef::Base(b) => {
            for f in [b.input, b.output, b.receive, b.send, b.typmod_in, b.typmod_out, b.analyze, b.subscript] {
                if f != 0 {
                    push(out, me, ObjectAddress::proc(f), DepType::Normal);
                }
            }
            if b.elem != 0 {
                push(out, me, ObjectAddress::type_(b.elem), DepType::Normal);
            }
        }
        TypeDef::Enum { .. } | TypeDef::Domain { .. } | TypeDef::Shell => {}
    }
}

/// Constructor functions belong to the type they build.
fn push_constructors(out: &mut Vec<DepEntry>, of: ObjectAddress, constructors: &[Oid]) {
    for f in constructors {
        push(out, ObjectAddress::proc(*f), of, DepType::Internal);
    }
}

fn derive_function(f: &Function, out: &mut Vec<DepEntry>) {
    let me = ObjectAddress::proc(f.oid);
    push(out, me, ObjectAddress::namespace(f.namespace), DepType::Normal);
    for e in &f.extensions {
        // Not `push`: the built-in `plpgsql` extension has a low OID but is not pinned.
        let referenced = ObjectAddress::new(ObjClass::Extension, *e);
        out.push(DepEntry { dependent: me, referenced, deptype: DepType::AutoExtension });
    }
    for a in &f.args {
        push(out, me, ObjectAddress::type_(a.type_oid), DepType::Normal);
        if let Some(d) = &a.default {
            push_expr_normal(out, me, d);
        }
    }
    if f.ret != 0 {
        push(out, me, ObjectAddress::type_(f.ret), DepType::Normal);
    }
    push(out, me, ObjectAddress::new(ObjClass::Language, f.language), DepType::Normal);
    if f.support != 0 {
        push(out, me, ObjectAddress::proc(f.support), DepType::Normal);
    }
    for d in &f.depends_on {
        push(out, me, *d, DepType::Normal);
    }
    if let Some(b) = &f.sql_body {
        push_expr_normal(out, me, b);
    }
}

/// Edges of the languages, and the membership of the preinstalled extension `plpgsql`.
fn derive_languages(snapshot: &CatalogSnapshot, out: &mut Vec<DepEntry>) {
    for l in snapshot.languages() {
        let me = ObjectAddress::new(ObjClass::Language, l.oid);
        for f in [l.call_handler, l.inline_handler, l.validator] {
            if f != 0 {
                push(out, me, ObjectAddress::proc(f), DepType::Normal);
            }
        }
    }
    let plpgsql = ObjectAddress::new(ObjClass::Extension, crate::builtin::EXTENSION_PLPGSQL);
    if snapshot.builtin_dropped(plpgsql.oid) {
        return;
    }
    push(out, ObjectAddress::new(ObjClass::Language, crate::builtin::LANG_PLPGSQL), plpgsql, DepType::Extension);
    for f in crate::builtin::PLPGSQL_HANDLERS {
        push(out, ObjectAddress::proc(f), plpgsql, DepType::Extension);
    }
}

/// Edges of the extensibility objects (amendment pgarbor-catalog-09), PG `makeOperatorDependencies`,
/// `AggregateCreate`, `CreateOpFamily`/`DefineOpClass`/`storeOperators`/`storeProcedures`,
/// `CastCreate`, `ConversionCreate`, `CollationCreate`, `InsertExtensionTuple` + `recordDependencyOnCurrentExtension`.
fn derive_ext(snapshot: &CatalogSnapshot, e: &ExtObject, out: &mut Vec<DepEntry>) {
    let proc = ObjectAddress::proc;
    let opr = |o: Oid| ObjectAddress::new(ObjClass::Operator, o);
    match e {
        // Entries of a dropped schema are removed when the statement finishes.
        ExtObject::DefaultAcl(_) | ExtObject::DependEdits(_) => {}
        ExtObject::Publication(_) | ExtObject::Subscription(_) => {}
        // PG `publication_add_relation`: the row goes with its publication or its table; the columns
        // of the column list and what the row filter names block a DROP, or take the row under CASCADE.
        ExtObject::PublicationRel(p) => {
            let me = ObjectAddress::new(ObjClass::PublicationRel, p.oid);
            push(out, me, ObjectAddress::new(ObjClass::Publication, p.publication), DepType::Auto);
            push(out, me, ObjectAddress::relation(p.relid), DepType::Auto);
            for attnum in p.columns.iter().flatten() {
                push(out, me, ObjectAddress::column(p.relid, *attnum), DepType::Normal);
            }
            let own = |d: &ObjectAddress| d.class == ObjClass::Relation && d.oid == p.relid && d.sub_id == 0;
            for d in p.qual.iter().flat_map(|q| &q.depends_on).filter(|d| !own(d)) {
                push(out, me, *d, DepType::Normal);
            }
        }
        ExtObject::PublicationSchema(p) => {
            let me = ObjectAddress::new(ObjClass::PublicationNamespace, p.oid);
            push(out, me, ObjectAddress::new(ObjClass::Publication, p.publication), DepType::Auto);
            push(out, me, ObjectAddress::namespace(p.schema), DepType::Auto);
        }
        ExtObject::Operator(o) => {
            let me = opr(o.oid);
            push(out, me, ObjectAddress::namespace(o.namespace), DepType::Normal);
            for t in [o.left, o.right, o.result] {
                if t != 0 {
                    push(out, me, ObjectAddress::type_(t), DepType::Normal);
                }
            }
            for f in [o.proc, o.restrict, o.join] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::Aggregate(a) => {
            let me = proc(a.fnoid);
            for f in [a.transfn, a.finalfn, a.combinefn, a.serialfn, a.deserialfn, a.mtransfn, a.minvtransfn, a.mfinalfn] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
            if a.sortop != 0 {
                push(out, me, opr(a.sortop), DepType::Normal);
            }
            for t in [a.transtype, a.mtranstype] {
                if t != 0 {
                    push(out, me, ObjectAddress::type_(t), DepType::Normal);
                }
            }
        }
        ExtObject::OpFamily(f) => {
            let me = ObjectAddress::new(ObjClass::OpFamily, f.oid);
            push(out, me, ObjectAddress::new(ObjClass::AccessMethod, f.method), DepType::Auto);
            push(out, me, ObjectAddress::namespace(f.namespace), DepType::Normal);
            for m in &f.operators {
                let dep = ObjectAddress::new(ObjClass::AmOp, m.oid);
                let hard = m.opclass != 0;
                push(out, dep, opr(m.operator), if hard { DepType::Normal } else { DepType::Auto });
                if hard {
                    push(out, dep, ObjectAddress::new(ObjClass::OpClass, m.opclass), DepType::Internal);
                } else {
                    push(out, dep, me, DepType::Auto);
                }
                if m.sortfamily != 0 {
                    push(out, dep, ObjectAddress::new(ObjClass::OpFamily, m.sortfamily), DepType::Normal);
                }
            }
            for m in &f.procs {
                let dep = ObjectAddress::new(ObjClass::AmProc, m.oid);
                let hard = m.opclass != 0;
                push(out, dep, proc(m.proc), if hard { DepType::Normal } else { DepType::Auto });
                if hard {
                    push(out, dep, ObjectAddress::new(ObjClass::OpClass, m.opclass), DepType::Internal);
                } else {
                    push(out, dep, me, DepType::Auto);
                }
            }
        }
        ExtObject::OpClass(c) => {
            let me = ObjectAddress::new(ObjClass::OpClass, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            push(out, me, ObjectAddress::new(ObjClass::OpFamily, c.family), DepType::Auto);
            push(out, me, ObjectAddress::type_(c.input_type), DepType::Normal);
            if c.key_type != 0 {
                push(out, me, ObjectAddress::type_(c.key_type), DepType::Normal);
            }
        }
        ExtObject::Cast(c) => {
            let me = ObjectAddress::new(ObjClass::Cast, c.oid);
            push(out, me, ObjectAddress::type_(c.source), DepType::Normal);
            push(out, me, ObjectAddress::type_(c.target), DepType::Normal);
            if c.func != 0 {
                push(out, me, proc(c.func), DepType::Normal);
            }
            // A function whose argument or result only reaches the cast's types through another
            // cast depends on that cast too (PG `CastCreate`'s `incastid` / `outcastid`).
            if let Some(f) = snapshot.function(c.func) {
                let into = f.in_arg_types().first().map(|&arg| (c.source, arg));
                for (from, to) in into.into_iter().chain([(f.ret, c.target)]) {
                    if let Some(via) = snapshot.user_casts().find(|v| v.source == from && v.target == to) {
                        push(out, me, ObjectAddress::new(ObjClass::Cast, via.oid), DepType::Normal);
                    }
                }
            }
        }
        ExtObject::EventTrigger(t) => {
            let me = ObjectAddress::new(ObjClass::EventTrigger, t.oid);
            push(out, me, proc(t.func), DepType::Normal);
        }
        // A built-in routine depends on nothing that can be dropped.
        ExtObject::BuiltinSchemaAcl(_) | ExtObject::BuiltinObjectAcl(_) => {}
        ExtObject::BuiltinRoutineAcl(_) | ExtObject::DroppedBuiltin(_) => {}
        // PG `changeDependencyFor`: a pinned object moved out of a pinned schema starts to depend on the new one.
        ExtObject::BuiltinNamed(b) => {
            if b.namespace != crate::builtin::PG_CATALOG_NAMESPACE {
                let class = if b.family { ObjClass::OpFamily } else { ObjClass::OpClass };
                push(out, ObjectAddress::new(class, b.oid), ObjectAddress::namespace(b.namespace), DepType::Normal);
            }
        }
        // Removed with the relation (`CatalogTxn::remove`).
        ExtObject::TypeAcl(_) | ExtObject::BuiltinRelationAcl(_) => {}
        ExtObject::RoleSetting(_) => {}
        ExtObject::ForeignDataWrapper(w) => {
            let me = ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid);
            for f in [w.handler, w.validator] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::ForeignServer(s) => {
            let me = ObjectAddress::new(ObjClass::ForeignServer, s.oid);
            push(out, me, ObjectAddress::new(ObjClass::ForeignDataWrapper, s.wrapper), DepType::Normal);
        }
        ExtObject::UserMapping(m) => {
            let me = ObjectAddress::new(ObjClass::UserMapping, m.oid);
            push(out, me, ObjectAddress::new(ObjClass::ForeignServer, m.server), DepType::Normal);
        }
        ExtObject::AccessMethod(a) => {
            let me = ObjectAddress::new(ObjClass::AccessMethod, a.oid);
            push(out, me, proc(a.handler), DepType::Normal);
        }
        ExtObject::Conversion(c) => {
            let me = ObjectAddress::new(ObjClass::Conversion, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            push(out, me, proc(c.proc), DepType::Normal);
        }
        ExtObject::Collation(c) => {
            let me = ObjectAddress::new(ObjClass::Collation, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
        }
        ExtObject::TsConfig(c) => {
            let me = ObjectAddress::new(ObjClass::TsConfig, c.oid);
            push(out, me, ObjectAddress::namespace(c.namespace), DepType::Normal);
            let dictionaries: std::collections::BTreeSet<_> = c.mappings.values().flatten().copied().collect();
            for dictionary in dictionaries {
                push(out, me, ObjectAddress::new(ObjClass::TsDictionary, dictionary), DepType::Normal);
            }
            if c.parser >= pgarbor_common::FIRST_NORMAL_OID {
                push(out, me, ObjectAddress::new(ObjClass::TsParser, c.parser), DepType::Normal);
            }
        }
        ExtObject::TsDict(d) => {
            let me = ObjectAddress::new(ObjClass::TsDictionary, d.oid);
            push(out, me, ObjectAddress::namespace(d.namespace), DepType::Normal);
            if d.template >= pgarbor_common::FIRST_NORMAL_OID {
                push(out, me, ObjectAddress::new(ObjClass::TsTemplate, d.template), DepType::Normal);
            }
        }
        ExtObject::TsParser(p) => {
            let me = ObjectAddress::new(ObjClass::TsParser, p.oid);
            push(out, me, ObjectAddress::namespace(p.namespace), DepType::Normal);
        }
        ExtObject::TsTemplate(t) => {
            let me = ObjectAddress::new(ObjClass::TsTemplate, t.oid);
            push(out, me, ObjectAddress::namespace(t.namespace), DepType::Normal);
        }
        ExtObject::Statistic(s) => {
            let me = ObjectAddress::new(ObjClass::Statistic, s.oid);
            for key in &s.keys {
                push(out, me, ObjectAddress::column(s.relation, *key), DepType::Auto);
            }
            // PG `CreateStatistics`: with expressions only, the object also hangs off the table itself.
            if s.keys.is_empty() {
                push(out, me, ObjectAddress::relation(s.relation), DepType::Auto);
            }
            for d in s.exprs.iter().flat_map(|e| &e.depends_on) {
                let own = d.class == ObjClass::Relation && d.oid == s.relation;
                push(out, me, *d, if own { DepType::Auto } else { DepType::Normal });
            }
            push(out, me, ObjectAddress::namespace(s.namespace), DepType::Normal);
        }
        // `derive_language` covers the builtin languages too.
        ExtObject::Language(_) => {}
        ExtObject::Transform(t) => {
            let me = ObjectAddress::new(ObjClass::Transform, t.oid);
            push(out, me, ObjectAddress::new(ObjClass::Language, t.language), DepType::Normal);
            push(out, me, ObjectAddress::type_(t.type_oid), DepType::Normal);
            for f in [t.from_sql, t.to_sql] {
                if f != 0 {
                    push(out, me, proc(f), DepType::Normal);
                }
            }
        }
        ExtObject::Extension(x) => {
            let me = ObjectAddress::new(ObjClass::Extension, x.oid);
            push(out, me, ObjectAddress::namespace(x.namespace), DepType::Normal);
            for r in &x.requires {
                push(out, me, ObjectAddress::new(ObjClass::Extension, *r), DepType::Normal);
            }
            for m in &x.members {
                push(out, *m, me, DepType::Extension);
            }
            for m in &x.auto_dependents {
                push(out, *m, me, DepType::AutoExtension);
            }
        }
    }
}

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
mod derive_tests {
    use super::*;
    use crate::data::CatalogData;
    use crate::persist::CatalogVersion;
    use pgarbor_types::TypeId;

    const NS: Oid = 2200;
    const T: Oid = 16400;
    const ROWTYPE: Oid = 16401;
    const SEQ: Oid = 16402;
    const IDX: Oid = 16403;
    const CON: Oid = 16404;
    const ATTRDEF: Oid = 16405;
    const CHK: Oid = 16406;

    fn rel(oid: Oid, name: &str, cols: Vec<Column>) -> Relation {
        Relation { filenode: 0,
            tablespace: 0,
            detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
            oid,
            name: name.into(),
            namespace: NS,
            kind: RelKind::Table,
            owner: 16384,
            persistence: Persistence::Permanent,
            on_commit: Default::default(),
            columns: cols,
            rowtype: oid + 1,
            array_type: 0,
            array_type_name: None,
            options: vec![],
            acl: None,
            replica_identity: ReplicaIdentity::Default,
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: None,
            partition_key: None,
            partition_of: None,
            of_type: None,
            access_method: 0,
            inherits: vec![],
        }
    }

    fn snapshot_of(data: CatalogData) -> CatalogSnapshot {
        CatalogSnapshot::build(CatalogVersion::ZERO, data).expect("snapshot")
    }

    fn has(g: &DepGraph, d: ObjectAddress, r: ObjectAddress, t: DepType) -> bool {
        g.entries().iter().any(|e| e.dependent == d && e.referenced == r && e.deptype == t)
    }

    fn constraint(oid: Oid, name: &str, kind: ConstraintKind, columns: Vec<i16>) -> Constraint {
        Constraint {
            oid,
            name: name.into(),
            namespace: NS,
            kind,
            table: T,
            domain: 0,
            columns,
            index: 0,
            deferrable: false,
            initially_deferred: false,
            validated: true,
            enforced: true,
            is_local: true,
            inh_count: 0,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            no_inherit: false,
            period: false,
            fk: None,
            check: None,
            parent: 0,
            triggers: Vec::new(),
        }
    }

    /// Bootstrap-equivalent base: `public` (2200) is persisted by `persist::bootstrap` (owner
    /// `pg_database_owner` 6171, as in `persist/meta.rs`), not synthesized by `CatalogSnapshot::build`,
    /// so every fixture that references namespace 2200 must carry it or validation fails with XX001.
    fn base_data() -> CatalogData {
        let mut data = CatalogData::default();
        data.namespaces.insert(NS, Namespace { oid: NS, name: "public".into(), owner: 6171, acl: None });
        data
    }

    fn serial_table() -> CatalogData {
        let mut data = base_data();
        let mut id = Column::new(1, "id", TypeId::INT4, 0);
        id.not_null = true;
        id.default = Some(ColumnDefault {
            oid: ATTRDEF,
            expr: StoredExpr::new("nextval('t_id_seq'::regclass)").with_deps(vec![ObjectAddress::relation(SEQ)]),
        });
        let mut r = rel(T, "t", vec![id, Column::new(2, "e", TypeId::INT4, 0)]);
        r.rowtype = ROWTYPE;
        data.relations.insert(T, r);
        data.sequences.insert(
            SEQ,
            Sequence {
                oid: SEQ,
                name: "t_id_seq".into(),
                namespace: NS,
                owner: 16384,
                persistence: Persistence::Permanent,
                type_oid: 23,
                start: 1,
                increment: 1,
                min: 1,
                max: i32::MAX as i64,
                cache: 1,
                cycle: false,
                owned_by: Some((T, 1)),
                identity: false,
                acl: None,
                column_acls: Default::default(),
            },
        );
        let mut pk = constraint(CON, "t_pkey", ConstraintKind::PrimaryKey, vec![1]);
        pk.index = IDX;
        data.constraints.insert(CON, pk);
        let mut chk = constraint(CHK, "t_e_check", ConstraintKind::Check, vec![2]);
        chk.check = Some(StoredExpr::new("(e > 0)").with_deps(vec![ObjectAddress::column(T, 2)]));
        data.constraints.insert(CHK, chk);
        data.indexes.insert(
            IDX,
            Index { checked_with: 0, filenode: 0,
                tablespace: 0,
                oid: IDX,
                name: "t_pkey".into(),
                namespace: NS,
                table: T,
                owner: 16384,
                method: IndexMethod::Btree,
                user_am: 0,
                keys: vec![IndexKey {
                    column: Some(1),
                    expr: None,
                    name: "id".into(),
                    type_id: TypeId::INT4,
                    collation: 0,
                    expr_collation: 0,
                    opclass: 1978,
                    descending: false,
                    nulls_first: false,
                    stat_target: None,
                    opclass_options: Vec::new(),
                    entry_collation: 0,
                }],
                n_key_columns: 1,
                unique: true,
                nulls_not_distinct: false,
                primary: true,
                exclusion: false,
                immediate: true,
                clustered: false,
                valid: true,
                state: Default::default(),
                replident: false,
                predicate: None,
                constraint: Some(CON),
                options: vec![],
                persistence: Persistence::Permanent,
                parent: 0,
                citext_by_ctype: true,
                keys_by_opclass: true,
            },
        );
        data
    }

    #[test]
    fn serial_primary_key_edges() {
        let g = DepGraph::build(&snapshot_of(serial_table())).expect("graph");
        let t = ObjectAddress::relation(T);
        let id = ObjectAddress::column(T, 1);
        let e = ObjectAddress::column(T, 2);
        assert!(has(&g, t, ObjectAddress::namespace(NS), DepType::Normal));
        assert!(has(&g, ObjectAddress::type_(ROWTYPE), t, DepType::Internal));
        // builtin type is pinned: no column -> type edge
        assert!(g.references_of(&id).iter().all(|d| d.referenced.class != ObjClass::Type));
        let ad = ObjectAddress::new(ObjClass::AttrDefault, ATTRDEF);
        assert!(has(&g, ad, id, DepType::Auto));
        assert!(has(&g, ad, ObjectAddress::relation(SEQ), DepType::Normal));
        assert!(has(&g, ObjectAddress::relation(SEQ), id, DepType::Auto));
        assert!(has(&g, ObjectAddress::relation(IDX), ObjectAddress::constraint(CON), DepType::Internal));
        assert!(!has(&g, ObjectAddress::relation(IDX), t, DepType::Auto));
        assert!(has(&g, ObjectAddress::constraint(CON), id, DepType::Auto));
        // CHECK: both Auto and Normal edge to the referenced column
        assert!(has(&g, ObjectAddress::constraint(CHK), e, DepType::Auto));
        assert!(has(&g, ObjectAddress::constraint(CHK), e, DepType::Normal));
    }

    /// PG `index_create`: an index with no plain key column (an expression over a column) depends on its
    /// whole table as well as on the column the expression names (`CREATE UNIQUE INDEX ON t(abs(id))`).
    #[test]
    fn expression_only_index_depends_on_table_and_column() {
        let mut data = serial_table();
        data.constraints.remove(&CON);
        if let Some(ix) = data.indexes.get_mut(&IDX) {
            ix.constraint = None;
            ix.primary = false;
            ix.keys = vec![IndexKey {
                column: None,
                expr: Some(StoredExpr::new("abs(id)").with_deps(vec![ObjectAddress::column(T, 1)])),
                name: "abs".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                opclass: 1978,
                opclass_options: Vec::new(),
                descending: false,
                nulls_first: false,
                stat_target: None,
                entry_collation: 0,
            }];
        }
        let g = DepGraph::build(&snapshot_of(data)).expect("graph");
        assert!(has(&g, ObjectAddress::relation(IDX), ObjectAddress::relation(T), DepType::Auto));
        assert!(has(&g, ObjectAddress::relation(IDX), ObjectAddress::column(T, 1), DepType::Auto));
    }

    #[test]
    fn identity_sequence_is_internal() {
        let mut data = serial_table();
        if let Some(s) = data.sequences.get_mut(&SEQ) {
            s.identity = true;
        }
        let g = DepGraph::build(&snapshot_of(data)).expect("graph");
        assert!(has(&g, ObjectAddress::relation(SEQ), ObjectAddress::column(T, 1), DepType::Internal));
    }

    #[test]
    fn view_depends_normal_on_each_dependency() {
        let mut data = serial_table();
        let mut v = rel(16410, "v", vec![Column::new(1, "e", TypeId::INT4, 0)]);
        v.kind = RelKind::View;
        v.view = Some(ViewDef {
            query: StoredExpr::new(" SELECT e\n   FROM t;")
                .with_deps(vec![ObjectAddress::column(T, 2), ObjectAddress::relation(T)]),
            check_option: None,
            populated: true,
        });
        data.relations.insert(16410, v);
        // A view that reads no column (`SELECT 1 FROM t`) keeps the whole-table reference.
        let mut w = rel(16411, "w", vec![Column::new(1, "one", TypeId::INT4, 0)]);
        w.kind = RelKind::View;
        w.view = Some(ViewDef {
            query: StoredExpr::new(" SELECT 1 AS one\n   FROM t;").with_deps(vec![ObjectAddress::relation(T)]),
            check_option: None,
            populated: true,
        });
        data.relations.insert(16411, w);
        let g = DepGraph::build(&snapshot_of(data)).expect("graph");
        let va = ObjectAddress::relation(16410);
        assert!(has(&g, va, ObjectAddress::column(T, 2), DepType::Normal));
        // PostgreSQL's pg_depend lists only the column for a view that reads one.
        assert!(!has(&g, va, ObjectAddress::relation(T), DepType::Normal));
        assert!(has(&g, ObjectAddress::relation(16411), ObjectAddress::relation(T), DepType::Normal));
    }

    #[test]
    fn language_depends_normal_on_its_validator() {
        // A user validator must stay referenced by the language, so DROP FUNCTION needs CASCADE (2BP01).
        let mut data = CatalogData::default();
        let lang = Language {
            oid: 16430,
            name: "lx".into(),
            owner: 10,
            is_pl: true,
            trusted: false,
            call_handler: crate::builtin::PLPGSQL_CALL_HANDLER,
            inline_handler: 0,
            validator: 16420,
            acl: None,
        };
        data.ext.insert(16430, ExtObject::Language(lang));
        let g = DepGraph::build(&snapshot_of(data)).expect("graph");
        let la = ObjectAddress::new(ObjClass::Language, 16430);
        assert!(has(&g, la, ObjectAddress::proc(16420), DepType::Normal));
    }

    #[test]
    fn role_deps_owner_and_acl() {
        let mut data = serial_table();
        if let Some(r) = data.relations.get_mut(&T) {
            r.acl = Some(vec![AclItem { grantee: 16500, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 }]);
        }
        let s = snapshot_of(data);
        let owner = role_dependencies(&s, 16384).expect("owner deps");
        assert!(owner.contains(&SharedDep { object: ObjectAddress::relation(T), kind: SharedDepKind::Owner }));
        let grantee = role_dependencies(&s, 16500).expect("acl deps");
        assert_eq!(grantee, vec![SharedDep { object: ObjectAddress::relation(T), kind: SharedDepKind::Acl }]);
    }

    #[test]
    fn role_deps_include_sequence_column_acls() {
        let mut data = serial_table();
        if let Some(s) = data.sequences.get_mut(&SEQ) {
            s.column_acls.insert(
                1,
                vec![AclItem { grantee: 16500, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 }],
            );
        }
        let s = snapshot_of(data);
        let grantee = role_dependencies(&s, 16500).expect("grantee deps");
        assert!(grantee.contains(&SharedDep { object: ObjectAddress::column(SEQ, 1), kind: SharedDepKind::Acl }));
        let owner = role_dependencies(&s, 16384).expect("owner deps");
        assert!(owner.contains(&SharedDep { object: ObjectAddress::relation(SEQ), kind: SharedDepKind::Owner }));
        assert!(!owner.iter().any(|d| d.object == ObjectAddress::column(SEQ, 1)));
    }

    #[test]
    fn role_deps_skip_owner_for_relation_column_acls() {
        let mut data = serial_table();
        if let Some(r) = data.relations.get_mut(&T) {
            r.set_column_acl(
                1,
                Some(vec![
                    AclItem { grantee: 16500, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 },
                    AclItem { grantee: 16384, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 },
                ]),
            );
        }
        let s = snapshot_of(data);
        let grantee = role_dependencies(&s, 16500).expect("grantee deps");
        assert!(grantee.contains(&SharedDep { object: ObjectAddress::column(T, 1), kind: SharedDepKind::Acl }));
        let owner = role_dependencies(&s, 16384).expect("owner deps");
        assert!(owner.contains(&SharedDep { object: ObjectAddress::relation(T), kind: SharedDepKind::Owner }));
        assert!(!owner.iter().any(|d| d.object == ObjectAddress::column(T, 1)));
    }
}
