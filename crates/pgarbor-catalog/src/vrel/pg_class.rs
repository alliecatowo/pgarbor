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
use crate::builtin::{self, relid};
use crate::model::relation::Relation;
use pgarbor_common::{Oid, Result};
use pgarbor_types::Datum;
use std::ops::ControlFlow;

#[path = "pg_class_rows.rs"]
mod rows;
use rows::{class_entries, class_row};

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
