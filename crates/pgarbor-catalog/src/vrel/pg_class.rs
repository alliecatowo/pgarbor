//! `pg_namespace`, `pg_class`, `pg_inherits`, `pg_sequence`, `pg_rewrite`. Lease CAT-28.
//! PG sources: `catalog/pg_class.h`, `pg_namespace.h`, `pg_inherits.h`, `pg_sequence.h`,
//! `pg_rewrite.h`; values below were checked against the PG 18.6 oracle.
//! Column lists: `builtin::system_rel(relid::PG_CLASS)` etc. Use `rowbuild::RowBuilder` + `d::*`.
//! Rows are ordered by `oid` ascending (pg_inherits by `inhrelid, inhseqno`).
//!
//! ## pg_namespace
//! One row per `snapshot.namespaces()` (builtin pg_catalog 11, pg_toast 99, information_schema 13293
//! plus persisted incl. `public`): `oid`, `nspname`, `nspowner`, `nspacl` (`d::acl_array`).
//! Fast path: eq on `oid` (col 0) or `nspname` (col 1).
//!
//! ## pg_class
//! Rows for (a) every builtin system relation of `builtin::SYSTEM_RELS` (tables 'r', views 'v',
//! indexes 'i'), (b) every user `Relation` (`snapshot.user_relations()`), (c) every user `Index`,
//! (d) every `Sequence`. Fast paths: eq on `oid` (col 0), `relname` (col 1) [+ `relnamespace` col 2].
//! Column derivation (oracle values for a fresh PG 18.6 table `t`, view `v`, matview `mv`, composite
//! `c`, index, sequence, unlogged table):
//! | column | value |
//! |---|---|
//! | oid, relname, relnamespace, relowner | object fields (system relations: owner 10, namespace from the entry) |
//! | reltype | `Relation::rowtype` (system: `SystemRel::rowtype`); indexes and sequences 0 |
//! | reloftype | `of_type`, else 0 |
//! | relam | tables/matviews 2 (heap); indexes `IndexMethod::am_oid` (system indexes 403); views, composite types, sequences 0 |
//! | relfilenode | the relation's OID for relkinds with storage (r, m, i, S, t); 0 for views and composite types (oracle) |
//! | reltablespace | that of the object; 1664 for the shared catalogs |
//! | relpages / reltuples | tables, matviews: 0 / -1.0; indexes: 1 / 0.0 (partitioned: 0 / 0.0); sequences: 1 / 1.0; views, composite: 0 / -1.0 (`Float4`) |
//! | relallvisible, relallfrozen | the stored statistics, else 0 |
//! | reltoastrelid | the catalog-only TOAST table (`Relation::toast`); a system catalog that PG gives a TOAST table reports it (`builtin::system_toasts`) |
//! | relhasindex | `!snapshot.indexes_of(oid).is_empty()` for tables (partitioned too) and matviews; false otherwise. System catalogs: `system_objects::has_index` |
//! | relisshared | true only for the shared catalogs `pg_authid, pg_auth_members, pg_database, pg_tablespace, pg_shdepend, pg_shdescription, pg_db_role_setting, pg_replication_origin, pg_subscription, pg_parameter_acl, pg_shseclabel` and their indexes |
//! | relpersistence | `Persistence::as_char`; system 'p' |
//! | relkind | `RelKind::as_char` (r i S v m c f p I t) |
//! | relnatts | `columns.len()` (dropped columns included; indexes `keys.len()`; sequences 3; system: `SystemRel::columns.len()`) |
//! | relchecks | number of `ConstraintKind::Check` constraints of the table (NOT NULL constraints excluded) |
//! | relhasrules | true for views and matviews (their `_RETURN` rule), else false |
//! | relhastriggers | true when user triggers exist |
//! | relhassubclass | true for an inheritance parent, and for a partitioned table or index with partitions |
//! | relrowsecurity / relforcerowsecurity | `Relation` fields |
//! | relispopulated | `ViewDef::populated` for matviews, true otherwise |
//! | relreplident | `ReplicaIdentity::as_char` for tables/matviews ('d' default); 'n' for views, indexes, sequences, composite types (oracle) |
//! | relispartition / relrewrite | true for partitions (tables and indexes) / 0 |
//! | relfrozenxid | tables, matviews and TOAST tables: `crate::frozen_xid`; `Oid(0)` otherwise |
//! | relminmxid | `Oid(1)` for tables and matviews, `Oid(0)` otherwise |
//! | relacl | `d::acl_array(acl)` |
//! | reloptions | `d::text_array` of `options`, NULL when empty |
//! | relpartbound | the bound's `FOR VALUES ...` text for a partition, NULL otherwise |
//!
//! ## pg_inherits
//! `Relation::inherits[i]` -> `(inhrelid = rel, inhparent = parent, inhseqno = i + 1, false)`;
//! `partition_of = Some((parent, _))` and `Index::parent` -> `(rel, parent, 1, false)`.
//!
//! ## pg_sequence
//! One row per `Sequence`: `seqrelid, seqtypid = type_oid, seqstart, seqincrement, seqmax, seqmin,
//! seqcache, seqcycle` (`Int8`, `Bool`). Fast path: eq on `seqrelid` (col 0).
//!
//! ## pg_rewrite
//! One `_RETURN` row per view/matview (user AND builtin system views): `oid` = the view's OID
//! (PGArbor does not allocate separate rule OIDs; documented), `rulename` "_RETURN", `ev_class` = view,
//! `ev_type` '1', `ev_enabled` 'O', `is_instead` true, `ev_qual` "<>", `ev_action` = the stored view
//! query text (`ViewDef::query.sql`; PG stores a serialized query tree - tools pass it only to
//! `pg_get_viewdef`/`pg_get_ruledef`, which this crate answers from the text).
use crate::vrel::rowbuild::expr_list;
use crate::printer::TextOwner;
use super::rowbuild::{d, RowBuilder};
use super::{define_vrel, Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{self, relid, SystemRel, SYSTEM_RELS};
use crate::model::constraint::ConstraintKind;
use crate::model::index::{Index, IndexMethod};
use crate::model::relation::{RelKind, Relation, TOAST_OPTION};
use crate::model::sequence::Sequence;
use crate::model::stats::index_pages;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_types::context::IoConfig;
use pgarbor_types::Datum;
use crate::env::CatalogEnv;
use std::ops::ControlFlow;

define_vrel!(
    /// Producer for `pg_namespace`.
    pub PgNamespace => relid::PG_NAMESPACE; scan(self, ctx, req) {
        pg_namespace_rows(ctx, req)
});

define_vrel!(
    /// Producer for `pg_class`.
    pub PgClass => relid::PG_CLASS; scan(self, ctx, req) {
        let mut rows = Vec::new();
        self.scan_stream(ctx, req, &mut |row| {
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(rows)
} scan_stream(self, ctx, req, emit) {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        for e in class_entries(snap, req) {
            if emit(class_row(snap, ctx, &e, schema)?)?.is_break() {
                return Ok(());
            }
        }
        Ok(())
});

define_vrel!(
    /// Producer for `pg_inherits`.
    pub PgInherits => relid::PG_INHERITS; scan(self, ctx, req) {
        pg_inherits_rows(ctx, req)
});

define_vrel!(
    /// Producer for `pg_partitioned_table`.
    pub PgPartitionedTable => relid::PG_PARTITIONED_TABLE; scan(self, ctx, req) {
        let schema = self.schema()?;
        let snap = ctx.env.snapshot();
        let mut rels: Vec<&Relation> = snap.user_relations().filter(|r| keep_oid(req, 0, r.oid)).collect();
        rels.sort_by_key(|r| r.oid);
        let mut rows = Vec::new();
        for rel in rels {
            let Some(key) = &rel.partition_key else { continue };
            let (classes, collations): (Vec<Oid>, Vec<Oid>) =
                crate::partition::key_items(ctx.env, rel).iter().map(|i| (i.opclass, i.collation)).unzip();
            let mut default = 0;
            for (child, bound) in crate::partition::partitions_of(snap, rel.oid)? {
                if bound == crate::partition::PartitionBound::Default {
                    default = child;
                }
            }
            let exprs = expr_list(ctx.env, TextOwner::Relation(rel.oid), &key.exprs);
            let mut b = RowBuilder::new(schema);
            b.set("partrelid", d::oid(rel.oid));
            b.set("partstrat", d::char_(key.strategy));
            b.set("partnatts", d::int2(count16(key.columns.len())));
            b.set("partdefid", d::oid(default));
            b.set("partattrs", d::int2vector(&key.columns));
            b.set("partclass", d::oidvector(&classes));
            b.set("partcollation", d::oidvector(&collations));
            b.set("partexprs", exprs);
            rows.push(b.finish()?);
        }
        Ok(rows)
});

define_vrel!(
    /// Producer for `pg_sequence`.
    pub PgSequence => relid::PG_SEQUENCE; scan(self, ctx, req) {
        pg_sequence_rows(ctx, req)
});

define_vrel!(
    /// Producer for `pg_rewrite`.
    pub PgRewrite => relid::PG_REWRITE; scan(self, ctx, req) {
        pg_rewrite_rows(ctx, req)
});


// ------------------------------------------------------------------ shared helpers

/// `pg_am` OID of the heap access method (tables and matviews).
const HEAP_AM: Oid = 2;
/// A transaction id as the 32-bit `xid` of a catalog column.
fn oid_of(xid: u64) -> Oid {
    xid as Oid
}

/// Marks the relations that have a `relfrozenxid`; [`class_row`] fills in the id.
const FIRST_NORMAL_XID: Oid = 3;
/// `FirstMultiXactId`: the constant `relminmxid` of tables and matviews.
const FIRST_MULTIXACT_ID: Oid = 1;

/// Keeps a row whose `oid` column `idx` passes every equality filter on that column. Filters of
/// another Datum type are ignored: the executor re-applies the WHERE clause, so a pre-filter may only
/// drop rows that cannot match.
pub(super) fn keep_oid(req: &ScanRequest, idx: usize, value: Oid) -> bool {
    req.eq.iter().all(|(i, datum)| *i != idx || !matches!(datum, Datum::Oid(o) if *o != value))
}

/// `name`/`text` variant of [`keep_oid`].
fn keep_name(req: &ScanRequest, idx: usize, value: &str) -> bool {
    req.eq.iter().all(|(i, datum)| *i != idx || !matches!(datum, Datum::Text(t) if t.as_str() != value))
}

/// Catalog counts saturate instead of wrapping (PG caps columns far below these limits).
fn count16(n: usize) -> i16 {
    i16::try_from(n).unwrap_or(i16::MAX)
}

fn count32(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// `text[]` of a reloptions-like list, NULL when empty.
fn text_or_null(values: &[String]) -> Datum {
    if values.is_empty() {
        Datum::Null
    } else {
        d::text_array(values)
    }
}

/// `pg_namespace`: every schema in OID order.
fn pg_namespace_rows(ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let schema = PgNamespace.schema()?;
    let mut rows = Vec::new();
    for ns in snap.namespaces() {
        if !keep_oid(req, 0, ns.oid) || !keep_name(req, 1, &ns.name) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("oid", d::oid(ns.oid));
        b.set("nspname", d::name(&ns.name));
        b.set("nspowner", d::oid(ns.owner));
        b.set("nspacl", d::acl_array(ns.acl.as_ref()));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// One `pg_class` entry before its row is built.
#[derive(Clone, Copy)]
enum ClassEntry<'a> {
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
fn class_entries<'a>(snap: &'a CatalogSnapshot, req: &ScanRequest) -> Vec<ClassEntry<'a>> {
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

/// One `pg_class` row for an entry.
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

fn class_row(snap: &CatalogSnapshot, ctx: &ScanContext, entry: &ClassEntry<'_>, schema: &'static SystemRel) -> Result<Row> {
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

/// `pg_inherits`: one row per parent edge (`inhseqno` 1-based, in `inherits` order), then the
/// partition edge; ordered by (`inhrelid`, `inhseqno`).
fn pg_inherits_rows(ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let schema = PgInherits.schema()?;
    let mut edges: Vec<(Oid, i32, Oid)> = Vec::new();
    for rel in snap.user_relations() {
        for (i, parent) in rel.inherits.iter().enumerate() {
            edges.push((rel.oid, count32(i + 1), *parent));
        }
        // PARTITION OF also records the parent in `inherits`: one edge, not two.
        if let Some((parent, _)) = rel.partition_of.as_ref().filter(|(p, _)| !rel.inherits.contains(p)) {
            edges.push((rel.oid, 1, *parent));
        }
    }
    for rel in snap.user_relations() {
        for index in snap.indexes_of(rel.oid).iter().filter(|i| i.parent != 0) {
            edges.push((index.oid, 1, index.parent));
        }
    }
    edges.sort_by_key(|(child, seqno, _)| (*child, *seqno));
    let mut rows = Vec::new();
    for (child, seqno, parent) in edges {
        if !keep_oid(req, 0, child) || !keep_oid(req, 1, parent) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("inhrelid", d::oid(child));
        b.set("inhparent", d::oid(parent));
        b.set("inhseqno", d::int4(seqno));
        b.set("inhdetachpending", d::bool_(snap.relation(child).is_some_and(|r| r.detach_pending)));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// `pg_sequence`: one row per sequence definition, in OID order.
fn pg_sequence_rows(ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let schema = PgSequence.schema()?;
    let mut rows = Vec::new();
    for seq in snap.data().sequences.values() {
        if !keep_oid(req, 0, seq.oid) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("seqrelid", d::oid(seq.oid));
        b.set("seqtypid", d::oid(seq.type_oid));
        b.set("seqstart", d::int8(seq.start));
        b.set("seqincrement", d::int8(seq.increment));
        b.set("seqmax", d::int8(seq.max));
        b.set("seqmin", d::int8(seq.min));
        b.set("seqcache", d::int8(seq.cache));
        b.set("seqcycle", d::bool_(seq.cycle));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// `pg_rewrite`: one `_RETURN` row per view or matview (builtin system views and user views),
/// in OID order. PGArbor reuses the view's OID as the rule OID.
fn pg_rewrite_rows(ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let schema = PgRewrite.schema()?;
    let mut views: Vec<(Oid, &str)> = Vec::new();
    for rel in builtin::builtin_relations() {
        if let Some(v) = &rel.view {
            views.push((rel.oid, v.query.sql.as_str()));
        }
    }
    for rel in snap.user_relations() {
        if let Some(v) = &rel.view {
            views.push((rel.oid, v.query.sql.as_str()));
        }
    }
    /// (oid, name, relation, event, enabled, instead, qual, action)
    type RuleRow = (Oid, String, Oid, u8, u8, bool, String, String);
    let mut rules: Vec<RuleRow> = views
        .into_iter()
        .map(|(oid, query)| (oid, "_RETURN".to_string(), oid, b'1', b'O', true, "<>".to_string(), query.to_string()))
        .collect();
    for rel in snap.user_relations() {
        for r in &rel.rules {
            // A condition reads `old` and `new`, as a trigger's WHEN does.
            let qual = r.qual.as_ref().map_or_else(|| "<>".to_string(), |q| {
                let stored = crate::StoredExpr { sql: q.clone(), ..crate::StoredExpr::default() };
                ctx.env.tree_stored(crate::printer::TextOwner::Trigger(rel.oid), &stored, None)
            });
            rules.push((r.oid, r.name.clone(), rel.oid, r.event, r.enabled, r.instead, qual, r.actions.join("; ")));
        }
    }
    for r in crate::system_objects::SYSTEM_RULES {
        // The stored trees are not reproduced; `pg_get_ruledef` has the definitions.
        let qual = if r.instead { "<>" } else { "(new.name = old.name)" };
        let action = if r.instead { "" } else { "SELECT set_config(old.name, new.setting, false)" };
        rules.push((r.oid, r.name.to_string(), r.relation, b'2', b'O', r.instead, qual.to_string(), action.to_string()));
    }
    rules.sort_by_key(|r| r.0);
    let mut rows = Vec::new();
    for (oid, name, class, event, enabled, instead, qual, action) in rules {
        if !keep_oid(req, 0, oid) || !keep_oid(req, 2, class) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("oid", d::oid(oid));
        b.set("rulename", d::name(&name));
        b.set("ev_class", d::oid(class));
        b.set("ev_type", d::char_(event));
        b.set("ev_enabled", d::char_(enabled));
        b.set("is_instead", d::bool_(instead));
        b.set("ev_qual", d::text(&qual));
        b.set("ev_action", d::text(&action));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] = &[&PgNamespace, &PgClass, &PgInherits, &PgPartitionedTable, &PgSequence, &PgRewrite];

/// Helper for tests/other producers: `pg_class.relisshared` set (module docs).
pub const SHARED_CATALOGS: &[Oid] = &[
    relid::PG_AUTHID,
    relid::PG_AUTH_MEMBERS,
    relid::PG_DATABASE,
    relid::PG_TABLESPACE,
    relid::PG_SHDEPEND,
    relid::PG_SHDESCRIPTION,
    relid::PG_DB_ROLE_SETTING,
    relid::PG_REPLICATION_ORIGIN,
    relid::PG_SUBSCRIPTION,
    relid::PG_PARAMETER_ACL,
    relid::PG_SHSECLABEL,
];

#[cfg(test)]
#[path = "pg_class_tests.rs"]
mod tests;
