//! `pg_publication`, `pg_publication_rel`, `pg_publication_namespace`, `pg_publication_tables` and
//! the rows of `pg_get_publication_tables`. PG reference: `catalog/pg_publication.c`.

use super::rowbuild::{d, opt_expr, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::relid;
use crate::env::CatalogEnv;
use crate::model::ext::{Publication, PublicationRel};
use crate::model::{GeneratedKind, Persistence, RelKind, Relation};
use crate::printer::TextOwner;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_types::Datum;

/// One table a publication publishes.
pub struct PublishedTable<'a> {
    pub publication: &'a Publication,
    pub relation: &'a Relation,
    /// The `pg_publication_rel` row that gives the column list and row filter; none for a table that
    /// is published because of `FOR ALL TABLES` or its schema.
    pub member: Option<&'a PublicationRel>,
}

impl PublishedTable<'_> {
    /// The published attribute numbers: the column list, else every column that can be sent.
    pub fn attnums(&self) -> Vec<i16> {
        if let Some(list) = self.member.and_then(|m| m.columns.clone()) {
            return list;
        }
        self.relation
            .columns
            .iter()
            .filter(|c| !c.dropped)
            .filter(|c| match c.generated {
                None => true,
                Some(GeneratedKind::Stored) => self.publication.generated_stored,
                Some(GeneratedKind::Virtual) => false,
            })
            .map(|c| c.attnum)
            .collect()
    }
}

/// `is_publishable_class`.
pub fn is_publishable(snap: &CatalogSnapshot, rel: &Relation) -> bool {
    matches!(rel.kind, RelKind::Table | RelKind::PartitionedTable)
        && rel.persistence == Persistence::Permanent
        && rel.oid >= pgarbor_common::FIRST_NORMAL_OID
        && snap.namespace(rel.namespace).is_some_and(|n| n.name != "pg_catalog" && n.name != "information_schema")
}

/// The table itself, or every leaf partition under it.
fn expand(snap: &CatalogSnapshot, table: Oid, via_root: bool, out: &mut Vec<Oid>) {
    if via_root || !snap.is_partitioned(table) {
        if !out.contains(&table) {
            out.push(table);
        }
        return;
    }
    for child in snap.partition_children(table) {
        expand(snap, child, via_root, out);
    }
}

/// The relations one publication names, in PG's order: table members, then schema members.
fn publication_relations(snap: &CatalogSnapshot, p: &Publication) -> Vec<Oid> {
    let via_root = p.via_partition_root;
    let mut out = Vec::new();
    if p.all_tables {
        for rel in snap.user_relations() {
            if !is_publishable(snap, rel) {
                continue;
            }
            let partition = snap.partition_parent(rel.oid).is_some();
            let partitioned = rel.kind == RelKind::PartitionedTable;
            if (via_root && !partition) || (!via_root && !partitioned) {
                out.push(rel.oid);
            }
        }
        return out;
    }
    for member in snap.publication_rels().into_iter().filter(|r| r.publication == p.oid) {
        expand(snap, member.relid, via_root, &mut out);
    }
    for schema in snap.publication_schemas().into_iter().filter(|r| r.publication == p.oid) {
        for rel in snap.user_relations() {
            if rel.namespace == schema.schema && is_publishable(snap, rel) {
                expand(snap, rel.oid, via_root, &mut out);
            }
        }
    }
    out
}

/// `pg_get_publication_tables`: the tables of the named publications. With any of them publishing
/// through partition roots, a partition whose ancestor is in the list is left out.
pub fn published_tables<'a>(snap: &'a CatalogSnapshot, names: &[&Publication]) -> Vec<PublishedTable<'a>> {
    let publications = snap.publications();
    let rels = snap.publication_rels();
    let schemas = snap.publication_schemas();
    let mut found: Vec<(&Publication, Oid)> = Vec::new();
    let mut via_root = false;
    for wanted in names {
        let Some(p) = publications.iter().find(|p| p.oid == wanted.oid).copied() else { continue };
        found.extend(publication_relations(snap, p).into_iter().map(|r| (p, r)));
        via_root |= p.via_partition_root;
    }
    let listed: Vec<Oid> = found.iter().map(|(_, r)| *r).collect();
    found
        .into_iter()
        .filter(|(_, r)| !via_root || !snap.attached_ancestors(*r).iter().any(|a| listed.contains(a)))
        .filter_map(|(p, r)| {
            let relation = snap.relation(r)?;
            let whole = p.all_tables || schemas.iter().any(|s| s.publication == p.oid && s.schema == relation.namespace);
            let member = rels.iter().find(|m| !whole && m.publication == p.oid && m.relid == r).copied();
            Some(PublishedTable { publication: p, relation, member })
        })
        .collect()
}

/// A row filter as `pg_get_expr` prints it.
pub fn filter_text(env: &CatalogEnv, member: Option<&PublicationRel>) -> Datum {
    member.map_or(Datum::Null, |m| opt_expr(env, TextOwner::Relation(m.relid), m.qual.as_ref()))
}

/// Producer for `pg_publication`.
#[derive(Clone, Copy, Debug)]
pub struct PgPublication;

impl VirtualRelation for PgPublication {
    fn oid(&self) -> Oid {
        relid::PG_PUBLICATION
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut out = Vec::new();
        for p in ctx.env.snapshot().publications() {
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(p.oid))
                .set("pubname", d::name(&p.name))
                .set("pubowner", d::oid(p.owner))
                .set("puballtables", d::bool_(p.all_tables))
                .set("pubinsert", d::bool_(p.insert))
                .set("pubupdate", d::bool_(p.update))
                .set("pubdelete", d::bool_(p.delete))
                .set("pubtruncate", d::bool_(p.truncate))
                .set("pubviaroot", d::bool_(p.via_partition_root))
                .set("pubgencols", d::char_(if p.generated_stored { b's' } else { b'n' }));
            out.push(b.finish()?);
        }
        Ok(out)
    }
}

/// Producer for `pg_publication_rel`.
#[derive(Clone, Copy, Debug)]
pub struct PgPublicationRel;

impl VirtualRelation for PgPublicationRel {
    fn oid(&self) -> Oid {
        relid::PG_PUBLICATION_REL
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut out = Vec::new();
        for m in ctx.env.snapshot().publication_rels() {
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(m.oid))
                .set("prpubid", d::oid(m.publication))
                .set("prrelid", d::oid(m.relid))
                .set("prqual", filter_text(ctx.env, Some(m)))
                .set("prattrs", m.columns.as_ref().map_or(Datum::Null, |c| d::int2vector(c)));
            out.push(b.finish()?);
        }
        Ok(out)
    }
}

/// Producer for `pg_publication_namespace`.
#[derive(Clone, Copy, Debug)]
pub struct PgPublicationNamespace;

impl VirtualRelation for PgPublicationNamespace {
    fn oid(&self) -> Oid {
        relid::PG_PUBLICATION_NAMESPACE
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut out = Vec::new();
        for m in ctx.env.snapshot().publication_schemas() {
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(m.oid)).set("pnpubid", d::oid(m.publication)).set("pnnspid", d::oid(m.schema));
            out.push(b.finish()?);
        }
        Ok(out)
    }
}

/// Producer for the view `pg_publication_tables`.
#[derive(Clone, Copy, Debug)]
pub struct PgPublicationTables;

impl VirtualRelation for PgPublicationTables {
    fn oid(&self) -> Oid {
        relid::PG_PUBLICATION_TABLES
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let snap = ctx.env.snapshot();
        let schema = self.schema()?;
        let mut out = Vec::new();
        for publication in snap.publications() {
            for table in published_tables(snap, &[publication]) {
                let attnums = table.attnums();
                let names: Vec<String> = table
                    .relation
                    .columns
                    .iter()
                    .filter(|c| attnums.contains(&c.attnum))
                    .map(|c| c.name.clone())
                    .collect();
                let schemaname = snap.namespace(table.relation.namespace).map(|n| n.name.clone()).unwrap_or_default();
                let mut b = RowBuilder::new(schema);
                b.set("pubname", d::name(&publication.name))
                    .set("schemaname", d::name(&schemaname))
                    .set("tablename", d::name(&table.relation.name))
                    .set("attnames", if names.is_empty() { Datum::Null } else { d::name_array(&names) })
                    .set("rowfilter", table.member.and_then(|m| m.qual.as_ref().map(|q| (m.relid, q))).map_or(Datum::Null, |(rel, q)| {
                        Datum::Text(ctx.env.list_stored(TextOwner::Relation(rel), q).into_owned())
                    }));
                out.push(b.finish()?);
            }
        }
        Ok(out)
    }
}

/// Producer for `pg_subscription`.
#[derive(Clone, Copy, Debug)]
pub struct PgSubscription;

impl VirtualRelation for PgSubscription {
    fn oid(&self) -> Oid {
        relid::PG_SUBSCRIPTION
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut out = Vec::new();
        for s in ctx.env.snapshot().subscriptions() {
            let mut b = RowBuilder::new(schema);
            b.set("oid", d::oid(s.oid))
                .set("subdbid", d::oid(s.database))
                .set("subskiplsn", Datum::Int8(s.skip_lsn as i64))
                .set("subname", d::name(&s.name))
                .set("subowner", d::oid(s.owner))
                .set("subenabled", d::bool_(s.enabled))
                .set("subbinary", d::bool_(s.binary))
                .set("substream", d::char_(s.streaming))
                .set("subtwophasestate", d::char_(if s.two_phase { b'p' } else { b'd' }))
                .set("subdisableonerr", d::bool_(s.disable_on_error))
                .set("subpasswordrequired", d::bool_(s.password_required))
                .set("subrunasowner", d::bool_(s.run_as_owner))
                .set("subfailover", d::bool_(s.failover))
                .set("subconninfo", d::text(&s.conninfo))
                .set("subslotname", s.slot_name.as_deref().map_or(Datum::Null, d::name))
                .set("subsynccommit", d::text(&s.synchronous_commit))
                .set("subpublications", d::text_array(&s.publications))
                .set("suborigin", d::text(&s.origin));
            out.push(b.finish()?);
        }
        Ok(out)
    }
}

/// Producer for `pg_stat_subscription_stats`: nothing replicates, so every count is zero.
#[derive(Clone, Copy, Debug)]
pub struct PgStatSubscriptionStats;

impl VirtualRelation for PgStatSubscriptionStats {
    fn oid(&self) -> Oid {
        relid::PG_STAT_SUBSCRIPTION_STATS
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        let schema = self.schema()?;
        let mut out = Vec::new();
        for s in ctx.env.snapshot().subscriptions() {
            let reset = ctx.session.statistics().and_then(|stats| stats.server().subscription_reset(stats.scope(), s.oid));
            let mut b = RowBuilder::new(schema);
            b.set("subid", d::oid(s.oid))
                .set("subname", d::name(&s.name))
                .set("stats_reset", reset.map_or(Datum::Null, Datum::TimestampTz));
            for counter in [
                "apply_error_count",
                "sync_error_count",
                "confl_insert_exists",
                "confl_update_origin_differs",
                "confl_update_exists",
                "confl_update_missing",
                "confl_delete_origin_differs",
                "confl_delete_missing",
                "confl_multiple_unique_conflicts",
            ] {
                b.set(counter, d::int8(0));
            }
            out.push(b.finish()?);
        }
        Ok(out)
    }
}

pub static RELATIONS: &[&dyn VirtualRelation] = &[
    &PgPublication,
    &PgPublicationRel,
    &PgPublicationNamespace,
    &PgPublicationTables,
    &PgSubscription,
    &PgStatSubscriptionStats,
];
