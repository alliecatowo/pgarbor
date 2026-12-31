//! `pg_class` entry collection, column derivation, and row assembly.
use super::super::rowbuild::{d, RowBuilder};
use super::super::{Row, ScanContext, ScanRequest};
use super::{count16, keep_name, keep_oid, text_or_null};
use crate::builtin::{self, SystemRel, SYSTEM_RELS};
use crate::env::CatalogEnv;
use crate::model::constraint::ConstraintKind;
use crate::model::index::{Index, IndexMethod};
use crate::model::relation::{RelKind, Relation, TOAST_OPTION};
use crate::model::sequence::Sequence;
use crate::model::stats::index_pages;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_types::context::IoConfig;
use pgarbor_types::Datum;

/// `pg_am` OID of the heap access method (tables and matviews).
const HEAP_AM: Oid = 2;
/// Marks the relations that have a `relfrozenxid`; [`class_row`] fills in the id.
const FIRST_NORMAL_XID: Oid = 3;
/// `FirstMultiXactId`: the constant `relminmxid` of tables and matviews.
const FIRST_MULTIXACT_ID: Oid = 1;

/// A transaction id as the 32-bit `xid` of a catalog column.
fn oid_of(xid: u64) -> Oid {
    xid as Oid
}

/// One `pg_class` entry before its row is built.
#[derive(Clone, Copy)]
pub(super) enum ClassEntry<'a> {
    /// A builtin system table, view or index (`SYSTEM_RELS`).
    System(&'static SystemRel),
    /// A user table, view, matview, composite type (or a builtin relation object).
    Relation(&'a Relation),
    Index(&'a Index),
    Sequence(&'a Sequence),
}

impl ClassEntry<'_> {
    fn oid(&self) -> Oid {
        match self {
            ClassEntry::System(r) => r.oid,
            ClassEntry::Relation(r) => r.oid,
            ClassEntry::Index(i) => i.oid,
            ClassEntry::Sequence(s) => s.oid,
        }
    }

    fn name(&self) -> &str {
        match self {
            ClassEntry::System(r) => r.name,
            ClassEntry::Relation(r) => r.name.as_str(),
            ClassEntry::Index(i) => i.name.as_str(),
            ClassEntry::Sequence(s) => s.name.as_str(),
        }
    }

    fn namespace(&self) -> Oid {
        match self {
            ClassEntry::System(r) => r.namespace,
            ClassEntry::Relation(r) => r.namespace,
            ClassEntry::Index(i) => i.namespace,
            ClassEntry::Sequence(s) => s.namespace,
        }
    }
}

/// Every `pg_class` entry that passes the request's filters, sorted by OID. The fast paths are
/// `oid` (direct lookups instead of a full walk), `relname` and `relnamespace`.
pub(super) fn class_entries<'a>(snap: &'a CatalogSnapshot, req: &ScanRequest) -> Vec<ClassEntry<'a>> {
    let data = snap.data();
    let mut out: Vec<ClassEntry<'a>> = Vec::new();
    match req.oid_eq_on(0) {
        Some(oid) => {
            out.extend(builtin::system_rel(oid).map(ClassEntry::System));
            out.extend(data.relations.get(&oid).map(ClassEntry::Relation));
            out.extend(snap.relation(oid).filter(|r| r.kind == RelKind::Toast).map(ClassEntry::Relation));
            out.extend(snap.index(oid).map(ClassEntry::Index));
            out.extend(data.sequences.get(&oid).map(ClassEntry::Sequence));
        }
        None => {
            out.extend(SYSTEM_RELS.iter().map(ClassEntry::System));
            out.extend(snap.user_relations().chain(snap.toast_tables()).map(ClassEntry::Relation));
            out.extend(data.indexes.values().chain(snap.toast_indexes()).map(ClassEntry::Index));
            out.extend(data.sequences.values().map(ClassEntry::Sequence));
        }
    }
    out.retain(|e| keep_oid(req, 0, e.oid()) && keep_name(req, 1, e.name()) && keep_oid(req, 2, e.namespace()));
    out.sort_by_key(|e| e.oid());
    out
}

/// The 34 `pg_class` columns of one entry. [`ClassCols::new`] supplies the defaults shared by every
/// kind; the kind-specific producers override the fields that differ.
struct ClassCols {
    oid: Oid,
    relname: String,
    relnamespace: Oid,
    reltype: Oid,
    reloftype: Oid,
    relowner: Oid,
    relam: Oid,
    relfilenode: Oid,
    reltablespace: Oid,
    relpages: i32,
    reltuples: f32,
    relallvisible: i32,
    relallfrozen: i32,
    reltoastrelid: Oid,
    relhasindex: bool,
    relisshared: bool,
    relpersistence: u8,
    relkind: u8,
    relnatts: i16,
    relchecks: i16,
    relhasrules: bool,
    relhastriggers: bool,
    relhassubclass: bool,
    relrowsecurity: bool,
    relforcerowsecurity: bool,
    relispopulated: bool,
    relreplident: u8,
    relispartition: bool,
    relrewrite: Oid,
    relfrozenxid: Oid,
    relminmxid: Oid,
    relacl: Datum,
    reloptions: Datum,
    relpartbound: Datum,
}

impl ClassCols {
    /// Defaults: no storage estimates (-1 / 0), no toast, no indexes, permanent, not shared,
    /// populated, replica identity 'n', every counter and xid 0, ACL/options/bound NULL.
    fn new(oid: Oid, name: &str, namespace: Oid, owner: Oid, relkind: u8) -> ClassCols {
        ClassCols {
            oid,
            relname: name.to_string(),
            relnamespace: namespace,
            reltype: 0,
            reloftype: 0,
            relowner: owner,
            relam: 0,
            relfilenode: 0,
            reltablespace: 0,
            relpages: 0,
            reltuples: -1.0,
            relallvisible: 0,
            relallfrozen: 0,
            reltoastrelid: 0,
            relhasindex: false,
            relisshared: false,
            relpersistence: b'p',
            relkind,
            relnatts: 0,
            relchecks: 0,
            relhasrules: false,
            relhastriggers: false,
            relhassubclass: false,
            relrowsecurity: false,
            relforcerowsecurity: false,
            relispopulated: true,
            relreplident: b'n',
            relispartition: false,
            relrewrite: 0,
            relfrozenxid: 0,
            relminmxid: 0,
            relacl: Datum::Null,
            reloptions: Datum::Null,
            relpartbound: Datum::Null,
        }
    }

    fn into_row(self, schema: &'static SystemRel) -> Result<Row> {
        let mut b = RowBuilder::new(schema);
        b.set("oid", d::oid(self.oid));
        b.set("relname", d::name(&self.relname));
        b.set("relnamespace", d::oid(self.relnamespace));
        b.set("reltype", d::oid(self.reltype));
        b.set("reloftype", d::oid(self.reloftype));
        b.set("relowner", d::oid(self.relowner));
        b.set("relam", d::oid(self.relam));
        b.set("relfilenode", d::oid(self.relfilenode));
        b.set("reltablespace", d::oid(self.reltablespace));
        b.set("relpages", d::int4(self.relpages));
        b.set("reltuples", d::float4(self.reltuples));
        b.set("relallvisible", d::int4(self.relallvisible));
        b.set("relallfrozen", d::int4(self.relallfrozen));
        b.set("reltoastrelid", d::oid(self.reltoastrelid));
        b.set("relhasindex", d::bool_(self.relhasindex));
        b.set("relisshared", d::bool_(self.relisshared));
        b.set("relpersistence", d::char_(self.relpersistence));
        b.set("relkind", d::char_(self.relkind));
        b.set("relnatts", d::int2(self.relnatts));
        b.set("relchecks", d::int2(self.relchecks));
        b.set("relhasrules", d::bool_(self.relhasrules));
        b.set("relhastriggers", d::bool_(self.relhastriggers));
        b.set("relhassubclass", d::bool_(self.relhassubclass));
        b.set("relrowsecurity", d::bool_(self.relrowsecurity));
        b.set("relforcerowsecurity", d::bool_(self.relforcerowsecurity));
        b.set("relispopulated", d::bool_(self.relispopulated));
        b.set("relreplident", d::char_(self.relreplident));
        b.set("relispartition", d::bool_(self.relispartition));
        b.set("relrewrite", d::oid(self.relrewrite));
        b.set("relfrozenxid", d::oid(self.relfrozenxid));
        b.set("relminmxid", d::oid(self.relminmxid));
        b.set("relacl", self.relacl);
        b.set("reloptions", self.reloptions);
        b.set("relpartbound", self.relpartbound);
        b.finish()
    }
}

/// Columns of a builtin system table, view or index. Owner is the bootstrap superuser (10).
fn system_class_cols(r: &SystemRel) -> ClassCols {
    let mut c = ClassCols::new(r.oid, r.name, r.namespace, builtin::BOOTSTRAP_SUPERUSER, r.kind);
    c.reltype = r.rowtype;
    c.relfilenode = if r.kind == b'v' { 0 } else { r.oid };
    c.relnatts = count16(r.columns.len());
    c.relam = match r.kind {
        b'r' => HEAP_AM,
        b'i' => IndexMethod::Btree.am_oid(),
        _ => 0,
    };
    c.relhasrules = r.kind == b'v';
    c.relisshared = builtin::is_shared_relation(r.oid);
    if c.relisshared {
        c.reltablespace = builtin::GLOBAL_TABLESPACE;
    }
    // Only the information_schema tables have the default replica identity.
    c.relreplident = if r.kind == b'r' && r.namespace != 11 { b'd' } else { b'n' };
    c.relhasindex = crate::system_objects::has_index(r.oid);
    if let Some((pages, tuples, visible)) = crate::builtin::system_statistics::system_size(r.oid) {
        (c.relpages, c.reltuples, c.relallvisible) = (pages, tuples, visible);
    }
    c.reltoastrelid = builtin::system_toasts::toast_of(r.oid).map_or(0, |t| t.table);
    // pg_stats, pg_stats_ext and pg_stats_ext_exprs.
    if matches!(r.oid, 12053 | 12058 | 12063) {
        c.reloptions = d::text_array(&["security_barrier=true".to_string()]);
    }
    if r.kind == b'r' {
        c.relfrozenxid = FIRST_NORMAL_XID;
        c.relminmxid = FIRST_MULTIXACT_ID;
    }
    if r.kind == b'i' {
        c.relpages = 1;
        c.reltuples = 0.0;
    }
    c
}

/// Columns of a user `Relation` (table, view, matview, composite type, ...).
fn relation_class_cols(snap: &CatalogSnapshot, rel: &Relation) -> ClassCols {
    let storage = matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::Toast);
    let mut c = ClassCols::new(rel.oid, &rel.name, rel.namespace, rel.owner, rel.kind.as_char());
    c.reltype = rel.rowtype;
    c.relam = match rel.access_method {
        0 if storage => HEAP_AM,
        am => am,
    };
    if let Some(stats) = snap.relation_stats(rel.oid) {
        c.relpages = stats.pages;
        c.reltuples = stats.tuples;
        c.relallvisible = stats.all_visible;
        c.relallfrozen = stats.all_frozen;
    }
    c.relfilenode = match rel.kind.has_storage() {
        false => 0,
        true if rel.filenode != 0 => rel.filenode,
        true => rel.oid,
    };
    c.relpersistence = rel.persistence.as_char();
    c.reltablespace = rel.tablespace;
    c.relisshared = builtin::is_shared_relation(rel.oid);
    c.relnatts = count16(rel.columns.len());
    c.relchecks = count16(snap.constraints_of(rel.oid).into_iter().filter(|k| k.kind == ConstraintKind::Check).count());
    c.relhasindex = (storage || rel.kind == RelKind::PartitionedTable) && (rel.had_index || !snap.indexes_of(rel.oid).is_empty());
    c.relispartition = rel.partition_of.is_some();
    c.relhassubclass = rel.had_subclass || snap.data().relations.values().any(|r| {
        r.inherits.contains(&rel.oid) || r.partition_of.as_ref().is_some_and(|(p, _)| *p == rel.oid)
    });
    c.relhasrules = matches!(rel.kind, RelKind::View | RelKind::MatView) || !rel.rules.is_empty();
    c.relhastriggers = rel.had_trigger || snap.has_triggers(rel.oid);
    c.relrowsecurity = rel.row_security;
    c.relforcerowsecurity = rel.force_row_security;
    c.relispopulated = match (&rel.kind, &rel.view) {
        (RelKind::MatView, Some(v)) => v.populated,
        _ => true,
    };
    c.relreplident = if matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
        rel.replica_identity.as_char()
    } else {
        b'n'
    };
    if storage {
        c.relfrozenxid = FIRST_NORMAL_XID;
        c.relminmxid = FIRST_MULTIXACT_ID;
    }
    c.relisshared = builtin::is_shared_relation(rel.oid);
    c.relacl = d::acl_array(rel.acl.as_ref());
    let own: Vec<String> = rel.options.iter().filter(|o| !o.starts_with(TOAST_OPTION)).cloned().collect();
    c.reloptions = text_or_null(&own);
    c.reltoastrelid = rel.toast.as_ref().map_or(0, |t| t.table);
    c.reloftype = rel.of_type.unwrap_or(0);
    c
}

/// Columns of a user index (`relkind` 'i', relnatts = all index columns including INCLUDE).
fn index_class_cols(snap: &CatalogSnapshot, idx: &Index) -> ClassCols {
    let partitioned = snap.is_partitioned(idx.oid);
    let kind = if partitioned { RelKind::PartitionedIndex } else { RelKind::Index };
    let mut c = ClassCols::new(idx.oid, &idx.name, idx.namespace, idx.owner, kind.as_char());
    c.relispartition = idx.parent != 0;
    // An index created ON ONLY the partitioned table has no partitions of its own.
    c.relhassubclass = partitioned && !snap.partition_children(idx.oid).is_empty();
    c.relam = idx.am_oid();
    // A partitioned index has no storage.
    c.relfilenode = if partitioned { 0 } else { snap.filenode_of(idx.oid) };
    // An index created on an empty table has its first pages.
    c.relpages = if partitioned { 0 } else { index_pages(idx.method, 0, 0) };
    c.reltuples = if idx.method == IndexMethod::Brin && !partitioned { 1.0 } else { 0.0 };
    if let Some(stats) = snap.relation_stats(idx.table).and_then(|t| t.index(idx.oid)) {
        c.relpages = stats.pages;
        c.reltuples = stats.tuples;
    }
    c.relpersistence = idx.persistence.as_char();
    c.relnatts = count16(idx.keys.len());
    c.reloptions = text_or_null(&idx.options);
    c.relisshared = builtin::is_shared_relation(idx.oid);
    c.reltablespace = idx.tablespace;
    c.relisshared = builtin::is_shared_relation(idx.oid);
    c
}

/// Columns of a sequence (fixed relnatts 3: last_value, log_cnt, is_called).
fn sequence_class_cols(seq: &Sequence) -> ClassCols {
    let mut c = ClassCols::new(seq.oid, &seq.name, seq.namespace, seq.owner, RelKind::Sequence.as_char());
    c.relfilenode = seq.oid;
    c.relpages = 1;
    c.reltuples = 1.0;
    c.relnatts = 3;
    c.relpersistence = seq.persistence.as_char();
    c.relacl = d::acl_array(seq.acl.as_ref());
    c
}

/// `relpartbound`: the bound as the session prints it, from the stored canonical text.
/// The key types come from the parent: a partition has no key of its own.
fn partition_bound_datum(snap: &CatalogSnapshot, env: &CatalogEnv, io: &IoConfig, rel: &Relation) -> Result<Datum> {
    let Some((parent, text)) = &rel.partition_of else { return Ok(Datum::Null) };
    let Some(parent) = snap.relation(*parent) else { return Ok(Datum::Null) };
    if let Some(tree) = crate::nodetree::partition_bound(env, parent, text) {
        return Ok(d::text(&tree));
    }
    let bound = crate::partition::PartitionBound::parse(text)?;
    Ok(d::text(&bound.to_sql_in(env, &crate::partition::key_types(parent), io)))
}

/// One `pg_class` row for an entry.
pub(super) fn class_row(snap: &CatalogSnapshot, ctx: &ScanContext, entry: &ClassEntry<'_>, schema: &'static SystemRel) -> Result<Row> {
    let cols = match *entry {
        ClassEntry::System(r) => {
            let mut c = system_class_cols(r);
            // A superuser's UPDATE of the size, or pg_restore_relation_stats on a system index.
            if let Some(stats) = snap.relation_stats(r.oid) {
                (c.relpages, c.reltuples, c.relallvisible) = (stats.pages, stats.tuples, stats.all_visible);
            } else if r.kind == b'i'
                && let Some(ix) = crate::system_objects::index(r.oid)
                && let Some(stats) = snap.relation_stats(ix.table).and_then(|t| t.index(r.oid))
            {
                (c.relpages, c.reltuples) = (stats.pages, stats.tuples);
            }
            if c.relfrozenxid != 0 {
                c.relfrozenxid = oid_of(snap.catalog_relfrozenxid(ctx.env.database(), ctx.session.oldest_xid()));
            }
            if let Some(rel) = snap.relation(r.oid) {
                c.relacl = d::acl_array(rel.acl.as_ref());
                // A built-in table that ALTER ... SET TABLESPACE moved (shared catalogs stay in pg_global).
                if !c.relisshared {
                    c.reltablespace = rel.tablespace;
                }
            }
            c
        }
        ClassEntry::Relation(rel) => {
            let mut c = relation_class_cols(snap, rel);
            if c.relfrozenxid != 0 {
                let oldest = ctx.session.oldest_xid();
                // The TOAST tables of the system catalogs are frozen with them.
                c.relfrozenxid = oid_of(if rel.oid < pgarbor_common::FIRST_NORMAL_OID {
                    snap.catalog_relfrozenxid(ctx.env.database(), oldest)
                } else {
                    snap.relfrozenxid(rel, oldest)
                });
            }
            c.relpartbound = partition_bound_datum(snap, ctx.env, ctx.io_config, rel)?;
            c
        }
        ClassEntry::Index(idx) => index_class_cols(snap, idx),
        ClassEntry::Sequence(seq) => sequence_class_cols(seq),
    };
    cols.into_row(schema)
}
