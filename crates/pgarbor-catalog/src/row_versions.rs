//! Which transaction and command wrote each row of a system catalog: its `xmin` and `cmin`.
//!
//! The catalogs are rows computed from stored objects, and one object holds the rows of several
//! catalogs: a table has one row in `pg_class`, one in `pg_attribute` for each column, and so on. So
//! the versions are kept with the object ([`ObjectVersions`], in the header of its stored value): the
//! one that created it, and the one that last changed each *part* that has a row of its own. A
//! change of a part is a change of its content.
//!
//! Compiled-in objects come from the bootstrap transaction ([`BOOTSTRAP`]). Objects of files written
//! before versions were kept are older than every transaction in use ([`FROZEN`]).
use std::collections::{BTreeMap, BTreeSet, HashMap};

use pgarbor_common::rowver::{put_varint, take_varint, FROZEN_XID};
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_types::Datum;

use crate::builtin::relid;
use crate::data::CatalogData;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;

/// Who wrote a catalog row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowVersion {
    /// Transaction (or subtransaction) id.
    pub xmin: u64,
    /// Command of that transaction.
    pub cid: u32,
}

/// PostgreSQL's `BootstrapTransactionId`.
pub const BOOTSTRAP: RowVersion = RowVersion { xmin: 1, cid: 0 };
/// PostgreSQL's `FrozenTransactionId`.
pub const FROZEN: RowVersion = RowVersion { xmin: FROZEN_XID, cid: 0 };

/// Parts of an object. A positive number below [`DEFAULT`] is the `attnum` of a column, and one from
/// [`FIRST_NORMAL_OID`] is the OID of a policy, a rule, an enum label, a member of an operator family or
/// a parent (for its `pg_inherits` row). Parts with [`SHARED`] are the `pg_shdepend` rows.
const MAIN: u32 = 0;
/// A `pg_shdepend` row of the object: see [`shared_part`].
const SHARED: u64 = 1 << 63;
/// Plus the `attnum`: the default of a column.
const DEFAULT: u32 = 0x1000;
const ROW_TYPE: u32 = 0x2001;
const VIEW_RULE: u32 = 0x2003;
const INDEX_ROW: u32 = 0x2004;
const SEQUENCE_ROW: u32 = 0x2005;
const FOREIGN_TABLE: u32 = 0x2006;
/// The `pg_class` rows of the TOAST table and of its index, and their rows that never change after them.
const TOAST_ROW: u32 = 0x2007;
const TOAST_INDEX_ROW: u32 = 0x2008;
const TOAST_CREATED: u32 = 0x2009;

/// The versions of the rows of one object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectVersions {
    /// Of every part without an entry in `changed`.
    created: RowVersion,
    changed: BTreeMap<u64, RowVersion>,
}

impl ObjectVersions {
    pub fn created(by: RowVersion) -> ObjectVersions {
        ObjectVersions { created: by, changed: BTreeMap::new() }
    }

    /// The version of the row that stands for the object itself.
    pub fn main(&self) -> RowVersion {
        self.of(MAIN)
    }

    fn of(&self, part: u32) -> RowVersion {
        self.changed.get(&u64::from(part)).copied().unwrap_or(self.created)
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        put_version(out, self.created);
        put_varint(out, self.changed.len() as u64);
        for (part, version) in &self.changed {
            put_varint(out, *part);
            put_version(out, *version);
        }
    }

    /// Reads what [`ObjectVersions::encode`] wrote and moves `rest` behind it.
    pub fn decode(rest: &mut &[u8]) -> Result<ObjectVersions> {
        let mut versions = ObjectVersions::created(take_version(rest)?);
        for _ in 0..take_varint(rest)? {
            let part = take_varint(rest)?;
            versions.changed.insert(part, take_version(rest)?);
        }
        Ok(versions)
    }
}

fn put_version(out: &mut Vec<u8>, v: RowVersion) {
    put_varint(out, v.xmin);
    put_varint(out, u64::from(v.cid));
}

fn take_version(rest: &mut &[u8]) -> Result<RowVersion> {
    Ok(RowVersion { xmin: take_varint(rest)?, cid: take_u32(rest)? })
}

fn take_u32(rest: &mut &[u8]) -> Result<u32> {
    u32::try_from(take_varint(rest)?).map_err(|_| PgError::corruption("invalid catalog row version"))
}

/// The versions of all stored objects and comments of a catalog.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CatalogVersions {
    pub(crate) objects: BTreeMap<(Oid, ObjKind), ObjectVersions>,
    pub(crate) comments: BTreeMap<DescriptionKey, RowVersion>,
    /// Versions of the security label rows (amendment pgarbor-catalog-seclabel).
    pub(crate) seclabels: BTreeMap<SecLabelKey, RowVersion>,
}

/// The version of a row nothing is recorded for.
fn unrecorded(oid: Oid) -> RowVersion {
    if oid < FIRST_NORMAL_OID { BOOTSTRAP } else { FROZEN }
}

impl CatalogVersions {
    /// The versions of `new`, written by `by` in place of `old`.
    pub(crate) fn after_change(&self, old: Option<&CatalogObject>, new: &CatalogObject, by: RowVersion) -> ObjectVersions {
        let shared = shared_dependencies(new);
        let Some(old) = old else {
            let mut versions = ObjectVersions::created(by);
            // Another object of the same OID may be older, so these rows carry their own version.
            versions.changed.extend(shared.into_iter().map(|part| (part, by)));
            return versions;
        };
        let mut versions = self
            .objects
            .get(&(new.oid(), new.kind()))
            .cloned()
            .unwrap_or_else(|| ObjectVersions::created(unrecorded(new.oid())));
        let mut members = Vec::new();
        for part in changed_parts(old, new, &mut members) {
            versions.changed.insert(u64::from(part), by);
        }
        let before = shared_dependencies(old);
        versions.changed.extend(shared.iter().filter(|part| !before.contains(part)).map(|part| (*part, by)));
        versions.changed.retain(|part, _| match u32::try_from(*part) {
            Ok(part) => part < FIRST_NORMAL_OID || members.contains(&part),
            Err(_) => shared.contains(part),
        });
        versions
    }

    /// Version of the `pg_shdepend` row `part` of the object `oid`.
    fn of_shared(&self, oid: Oid, part: u64) -> RowVersion {
        let objects = self.objects.range((oid, ObjKind::Namespace)..=(oid, ObjKind::ParameterAcl));
        objects.filter_map(|(_, versions)| versions.changed.get(&part)).max().copied().unwrap_or_else(|| self.created(oid))
    }

    /// Version of part `part` of the object `oid`. Several objects may share an OID: a type and its
    /// privileges, a function and its aggregate. The row shows the last change of any of them.
    fn of(&self, oid: Oid, part: u32) -> RowVersion {
        self.objects
            .range((oid, ObjKind::Namespace)..=(oid, ObjKind::ParameterAcl))
            .filter(|((_, kind), _)| *kind != ObjKind::Stats)
            .map(|(_, versions)| versions.of(part))
            .max()
            .unwrap_or(unrecorded(oid))
    }
}

/// The parts of `new` that differ from `old`. `members` receives the parts of `new` that are named by
/// their OID.
fn changed_parts(old: &CatalogObject, new: &CatalogObject, members: &mut Vec<Oid>) -> Vec<u32> {
    let mut parts = Vec::new();
    let mut note = |part: u32, changed: bool| {
        if changed {
            parts.push(part);
        }
    };
    match (old, new) {
        (CatalogObject::Relation(old), CatalogObject::Relation(new)) => {
            let fdw = |r: &Relation, attnum| r.foreign.as_ref().and_then(|f| f.columns.get(&attnum).cloned());
            for c in &new.columns {
                let attnum = c.attnum as u32;
                let before = old.columns.iter().find(|o| o.attnum == c.attnum);
                // A new default is a change of the column too.
                note(attnum, before.is_none_or(|b| b != c || fdw(old, c.attnum) != fdw(new, c.attnum)));
                note(DEFAULT + attnum, before.is_none_or(|b| b.default != c.default));
            }
            for p in &new.policies {
                members.push(p.oid);
                note(p.oid, old.policies.iter().find(|o| o.oid == p.oid) != Some(p));
            }
            for r in &new.rules {
                members.push(r.oid);
                note(r.oid, old.rules.iter().find(|o| o.oid == r.oid) != Some(r));
            }
            note(ROW_TYPE, (&old.name, old.namespace, old.owner) != (&new.name, new.namespace, new.owner));
            // Each parent has a `pg_inherits` row of its own.
            let before = crate::txn::parents(old);
            for p in crate::txn::parents(new) {
                members.push(p);
                // DETACH .. CONCURRENTLY marks the row of the partition edge.
                let marked = old.detach_pending != new.detach_pending && new.partition_of.as_ref().is_some_and(|(q, _)| *q == p);
                note(p, !before.contains(&p) || marked);
            }
            note(VIEW_RULE, old.view.as_ref().map(|v| &v.query) != new.view.as_ref().map(|v| &v.query));
            let foreign = |r: &Relation| r.foreign.as_ref().map(|f| (f.server, f.options.clone()));
            note(FOREIGN_TABLE, foreign(old) != foreign(new));
            note(MAIN, class_row(old) != class_row(new));
            // PG rewrites them with the owner and the persistence; setting storage parameters of the
            // table rewrites the TOAST table's row too, but not its index's.
            let added = old.toast != new.toast;
            let stored = added || old.owner != new.owner || old.persistence != new.persistence;
            note(TOAST_CREATED, added);
            note(TOAST_INDEX_ROW, stored);
            note(TOAST_ROW, stored || old.options != new.options);
        }
        (CatalogObject::Index(old), CatalogObject::Index(new)) => {
            if new.parent != 0 {
                members.push(new.parent);
                note(new.parent, old.parent != new.parent);
            }
            for (i, key) in new.keys.iter().enumerate() {
                note(i as u32 + 1, old.keys.get(i) != Some(key));
            }
            let flags = |i: &Index| (i.clustered, (i.valid, i.is_ready(), i.is_live()), i.replident, i.unique, i.primary, i.exclusion, i.immediate);
            note(INDEX_ROW, flags(old) != flags(new) || old.predicate != new.predicate);
            let class = |i: &Index| (i.name.clone(), i.namespace, i.owner, i.options.clone(), i.persistence, i.parent);
            note(MAIN, class(old) != class(new));
        }
        (CatalogObject::Sequence(old), CatalogObject::Sequence(new)) => {
            let own = |s: &Sequence| (s.type_oid, s.start, s.increment, s.min, s.max, s.cache, s.cycle);
            note(SEQUENCE_ROW, own(old) != own(new));
            let same = Sequence {
                type_oid: new.type_oid,
                start: new.start,
                increment: new.increment,
                min: new.min,
                max: new.max,
                cache: new.cache,
                cycle: new.cycle,
                owned_by: new.owned_by,
                identity: new.identity,
                ..old.clone()
            };
            note(MAIN, same != *new);
        }
        (CatalogObject::Type(old), CatalogObject::Type(new)) => {
            if let (TypeDef::Enum { labels: before }, TypeDef::Enum { labels }) = (&old.def, &new.def) {
                for l in labels {
                    members.push(l.oid);
                    note(l.oid, before.iter().find(|b| b.oid == l.oid) != Some(l));
                }
                note(MAIN, TypeObj { def: new.def.clone(), ..old.clone() } != *new);
            } else {
                note(MAIN, old != new);
            }
        }
        (CatalogObject::Ext(ExtObject::OpFamily(old)), CatalogObject::Ext(ExtObject::OpFamily(new))) => {
            for o in &new.operators {
                members.push(o.oid);
                note(o.oid, old.operators.iter().find(|b| b.oid == o.oid) != Some(o));
            }
            for p in &new.procs {
                members.push(p.oid);
                note(p.oid, old.procs.iter().find(|b| b.oid == p.oid) != Some(p));
            }
            note(MAIN, (&old.name, old.namespace, old.owner) != (&new.name, new.namespace, new.owner));
        }
        _ => note(MAIN, old != new),
    }
    parts
}

/// The part of the `pg_shdepend` row by which the object, or its column `subid`, depends on `role`.
fn shared_part(owns: bool, subid: i32, role: Oid) -> u64 {
    let subid = u64::from(subid.unsigned_abs() & 0xffff);
    SHARED | u64::from(owns) << 62 | subid << 32 | u64::from(role)
}

/// The `pg_shdepend` rows an object makes (see [`crate::depend::role_dependencies`]). Pinned roles have
/// none.
fn shared_dependencies(obj: &CatalogObject) -> BTreeSet<u64> {
    let mut parts = BTreeSet::new();
    let mut note = |subid: i16, owner: Option<Oid>, acl: Option<&Acl>| {
        let subid = i32::from(subid);
        if let Some(owner) = owner.filter(|o| *o >= FIRST_NORMAL_OID) {
            parts.insert(shared_part(true, subid, owner));
        }
        for item in acl.into_iter().flatten() {
            for role in [item.grantee, item.grantor] {
                if role >= FIRST_NORMAL_OID && owner != Some(role) {
                    parts.insert(shared_part(false, subid, role));
                }
            }
        }
    };
    match obj {
        CatalogObject::Namespace(n) => note(0, Some(n.owner), n.acl.as_ref()),
        CatalogObject::Relation(r) => {
            note(0, Some(r.owner), r.acl.as_ref());
            for c in r.columns.iter().filter(|c| !c.dropped) {
                note(c.attnum, None, c.acl.as_ref());
            }
        }
        CatalogObject::Index(i) => note(0, Some(i.owner), None),
        CatalogObject::Sequence(s) => note(0, Some(s.owner), s.acl.as_ref()),
        CatalogObject::Type(t) => note(0, Some(t.owner), t.acl.as_ref()),
        CatalogObject::Function(f) => note(0, Some(f.owner), f.acl.as_ref()),
        CatalogObject::Database(d) => note(0, Some(d.owner), d.acl.as_ref()),
        CatalogObject::ParameterAcl(p) => note(0, None, Some(&p.acl)),
        CatalogObject::Ext(ext) => match ext {
            ExtObject::Operator(o) => note(0, Some(o.owner), None),
            ExtObject::OpFamily(f) => note(0, Some(f.owner), None),
            ExtObject::OpClass(c) => note(0, Some(c.owner), None),
            ExtObject::Conversion(c) => note(0, Some(c.owner), None),
            ExtObject::Collation(c) => note(0, Some(c.owner), None),
            ExtObject::Extension(e) => note(0, Some(e.owner), None),
            ExtObject::TsConfig(c) => note(0, Some(c.owner), None),
            ExtObject::TsDict(d) => note(0, Some(d.owner), None),
            ExtObject::Statistic(s) => note(0, Some(s.owner), None),
            ExtObject::Language(l) => note(0, Some(l.owner), l.acl.as_ref()),
            ExtObject::EventTrigger(t) => note(0, Some(t.owner), None),
            ExtObject::ForeignDataWrapper(w) => note(0, Some(w.owner), w.acl.as_ref()),
            ExtObject::ForeignServer(s) => note(0, Some(s.owner), s.acl.as_ref()),
            ExtObject::UserMapping(m) => note(0, Some(m.user), None),
            ExtObject::BuiltinNamed(b) => note(0, Some(b.owner), None),
            ExtObject::BuiltinRoutineAcl(a) => note(0, None, a.acl.as_ref()),
            ExtObject::BuiltinSchemaAcl(a) => note(0, None, Some(&a.acl)),
            ExtObject::TypeAcl(a) => note(0, None, Some(&a.acl)),
            ExtObject::BuiltinRelationAcl(a) => {
                note(0, None, a.acl.as_ref());
                for (attnum, acl) in &a.columns {
                    note(*attnum, None, Some(acl));
                }
            }
            _ => {}
        },
        _ => {}
    }
    parts
}

/// The relation with only what its `pg_class` row shows. The flags that an old child or index leaves
/// behind are not written by the statement that drops it.
fn class_row(r: &Relation) -> (usize, bool, Relation) {
    let own = Relation {
        columns: Vec::new(),
        policies: Vec::new(),
        rules: Vec::new(),
        inherits: Vec::new(),
        foreign: None,
        detach_pending: false,
        had_subclass: false,
        had_index: false,
            had_trigger: false, unlisted: false,
        view: r.view.clone().map(|v| ViewDef { query: Default::default(), ..v }),
        ..r.clone()
    };
    (r.columns.len(), r.rules.is_empty(), own)
}

/// Finds the versions of the rows of one system catalog.
pub struct RowVersions<'a> {
    snapshot: &'a CatalogSnapshot,
    relation: Oid,
    /// OIDs with a catalog row that are stored within another object, with the part that holds them.
    within: HashMap<Oid, (Oid, u32)>,
}

impl<'a> RowVersions<'a> {
    pub fn new(snapshot: &'a CatalogSnapshot, relation: Oid) -> RowVersions<'a> {
        let data: &CatalogData = snapshot.data();
        let mut within = HashMap::new();
        for r in data.relations.values() {
            within.insert(r.rowtype, (r.oid, ROW_TYPE));
            within.insert(r.array_type, (r.oid, ROW_TYPE));
            if let Some(toast) = &r.toast {
                within.insert(toast.table, (r.oid, TOAST_ROW));
                within.insert(toast.index, (r.oid, TOAST_INDEX_ROW));
            }
            within.extend(r.policies.iter().map(|p| (p.oid, (r.oid, p.oid))));
            within.extend(r.rules.iter().map(|rule| (rule.oid, (r.oid, rule.oid))));
        }
        for t in data.types.values() {
            within.insert(t.array_type, (t.oid, MAIN));
        }
        within.remove(&0);
        RowVersions { snapshot, relation, within }
    }

    fn object(&self, oid: Oid, part: u32) -> RowVersion {
        let versions = &self.snapshot.data().versions;
        match self.within.get(&oid) {
            // The other rows of a TOAST table and its index (columns, `pg_index`) are as old as they are.
            Some((owner, TOAST_ROW | TOAST_INDEX_ROW)) if part != MAIN => versions.of(*owner, TOAST_CREATED),
            Some((owner, own_part)) => versions.of(*owner, if part == MAIN { *own_part } else { part }),
            None => versions.of(oid, part),
        }
    }

    /// The version of a row of the catalog, found by its columns.
    pub fn of(&self, row: &[Datum]) -> Result<RowVersion> {
        let oid = |i: usize| match row.get(i) {
            Some(Datum::Oid(oid)) => Ok(*oid),
            _ => Err(PgError::internal(format!("row of system catalog {} without an OID in column {}", self.relation, i + 1))),
        };
        let number = |i: usize| match row.get(i) {
            Some(Datum::Int2(n)) => i32::from(*n),
            Some(Datum::Int4(n)) => *n,
            _ => 0,
        };
        let comments = &self.snapshot.data().versions.comments;
        let comment = |objsubid| -> Result<RowVersion> {
            let key = DescriptionKey { objoid: oid(0)?, classoid: oid(1)?, objsubid };
            let recorded = comments.get(&key).copied();
            Ok(recorded.unwrap_or(if self.snapshot.data().descriptions.contains_key(&key) { FROZEN } else { BOOTSTRAP }))
        };
        let text = |i: usize| match row.get(i) {
            Some(Datum::Text(t)) => Ok(t.clone()),
            _ => Err(PgError::internal(format!("row of system catalog {} without text in column {}", self.relation, i + 1))),
        };
        let seclabel = |objsubid: i32, provider: String| -> Result<RowVersion> {
            let key = SecLabelKey { target: DescriptionKey { objoid: oid(0)?, classoid: oid(1)?, objsubid }, provider };
            let data = self.snapshot.data();
            Ok(data.versions.seclabels.get(&key).copied().unwrap_or(if data.seclabels.contains_key(&key) { FROZEN } else { BOOTSTRAP }))
        };
        let column = |i: usize| u32::try_from(number(i)).unwrap_or(MAIN);
        Ok(match self.relation {
            relid::PG_ATTRIBUTE => {
                // The system columns of a relation come with it.
                match u32::try_from(number(4)) {
                    Ok(attnum) if attnum > 0 => self.object(oid(0)?, attnum),
                    _ => self.snapshot.data().versions.created(self.owner(oid(0)?)),
                }
            }
            relid::PG_ATTRDEF => self.object(oid(1)?, DEFAULT + column(2)),
            relid::PG_INDEX => self.object(oid(0)?, INDEX_ROW),
            relid::PG_SEQUENCE => self.object(oid(0)?, SEQUENCE_ROW),
            relid::PG_INHERITS => self.object(oid(0)?, oid(1)?),
            relid::PG_FOREIGN_TABLE => self.object(oid(0)?, FOREIGN_TABLE),
            relid::PG_ENUM => self.object(oid(1)?, oid(0)?),
            relid::PG_AMOP | relid::PG_AMPROC => self.object(oid(1)?, oid(0)?),
            relid::PG_REWRITE if !self.within.contains_key(&oid(0)?) => self.object(oid(2)?, VIEW_RULE),
            relid::PG_DESCRIPTION => comment(number(2))?,
            relid::PG_SECLABEL => seclabel(number(2), text(3)?)?,
            relid::PG_SHSECLABEL => seclabel(0, text(2)?)?,
            relid::PG_SHDESCRIPTION => comment(0)?,
            // A dependency is recorded with the object that depends.
            relid::PG_DEPEND => self.snapshot.data().versions.created(self.owner(oid(1)?)),
            relid::PG_SHDEPEND => {
                let owns = matches!(row.get(6), Some(Datum::Char(b'o')));
                let part = shared_part(owns, number(3), oid(5)?);
                self.snapshot.data().versions.of_shared(self.owner(oid(2)?), part)
            }
            relid::PG_STATISTIC => {
                let owner = oid(0)?;
                let recorded = self.snapshot.data().versions.objects.get(&(owner, ObjKind::Stats));
                recorded.map_or(unrecorded(owner), |v| v.of(MAIN))
            }
            relid::PG_DB_ROLE_SETTING => {
                let (database, role) = (oid(0)?, oid(1)?);
                let mut settings = self.snapshot.data().ext.values().filter_map(|o| match o {
                    ExtObject::RoleSetting(s) if s.database == database && s.role == role => Some(s.oid),
                    _ => None,
                });
                self.object(settings.next().unwrap_or(if database == 0 { role } else { database }), MAIN)
            }
            // Rows without an OID, as in information_schema.sql_features, are compiled in.
            _ => match row.first() {
                Some(Datum::Oid(oid)) => self.object(*oid, MAIN),
                _ => BOOTSTRAP,
            },
        })
    }

    fn owner(&self, oid: Oid) -> Oid {
        self.within.get(&oid).map_or(oid, |(owner, _)| *owner)
    }
}

impl CatalogVersions {
    /// The version that created the object `oid`.
    pub(crate) fn created(&self, oid: Oid) -> RowVersion {
        let objects = self.objects.range((oid, ObjKind::Namespace)..=(oid, ObjKind::ParameterAcl));
        objects.map(|(_, versions)| versions.created).min().unwrap_or(unrecorded(oid))
    }
}
