//! `pg_statistic`, `pg_statistic_ext`, `pg_statistic_ext_data` and the views `pg_stats`,
//! `pg_stats_ext`, `pg_stats_ext_exprs`, produced from the statistics ANALYZE recorded.
//!
//! `pg_mcv_list` has no readable form in PG either; `stxdmcv` holds opaque bytes of our own.
use crate::vrel::rowbuild::expr_list;
use crate::printer::TextOwner;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::array::Array;
use pgarbor_types::{Datum, TypeId};

use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::acl::RoleGraph;
use crate::builtin::relid;
use crate::ddl::statistics::statistics_expressions;
use crate::model::stats::*;
use crate::model::Relation;
use crate::snapshot::CatalogSnapshot;
use crate::sysfuncs::privs::can_select_column;

pub(super) const RELATIONS: &[&dyn VirtualRelation] = &[
    &Producer(relid::PG_STATISTIC, pg_statistic),
    &Producer(relid::PG_STATISTIC_EXT, pg_statistic_ext),
    &Producer(relid::PG_STATISTIC_EXT_DATA, pg_statistic_ext_data),
    &Producer(relid::PG_STATS, pg_stats),
    &Producer(relid::PG_STATS_EXT, pg_stats_ext),
    &Producer(relid::PG_STATS_EXT_EXPRS, pg_stats_ext_exprs),
];

type Produce = fn(&ScanContext, &dyn VirtualRelation) -> Result<Vec<Row>>;

struct Producer(Oid, Produce);

impl VirtualRelation for Producer {
    fn oid(&self) -> Oid {
        self.0
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        (self.1)(ctx, self)
    }
}

const SLOTS: usize = 5;

fn float4_array(v: &[f32]) -> Datum {
    Datum::array(Array::from_vec(TypeId::FLOAT4.oid, v.iter().map(|x| Datum::Float4(*x)).collect()))
}

fn float8_array(v: impl Iterator<Item = f64>) -> Datum {
    Datum::array(Array::from_vec(TypeId::FLOAT8.oid, v.map(Datum::Float8).collect()))
}

fn values_array(slot: &StatSlot) -> Datum {
    Datum::array(Array::from_vec(slot.value_type, slot.values.clone()))
}

/// Every relation or index with column statistics, with the OID they are filed under.
fn column_rows(snap: &CatalogSnapshot) -> Vec<(Oid, &ColumnStats)> {
    let mut out = Vec::new();
    for stats in snap.data().stats.values() {
        out.extend(stats.columns.iter().map(|c| (stats.relation, c)));
        for index in &stats.indexes {
            out.extend(index.columns.iter().map(|c| (index.index, c)));
        }
    }
    out.sort_by_key(|(oid, c)| (*oid, c.attnum, c.inherited));
    out
}

fn statistic_row(schema: &dyn VirtualRelation, relation: Oid, c: &ColumnStats) -> Result<Row> {
    let mut b = RowBuilder::new(schema.schema()?);
    b.set("starelid", d::oid(relation))
        .set("staattnum", d::int2(c.attnum))
        .set("stainherit", d::bool_(c.inherited))
        .set("stanullfrac", d::float4(c.null_frac))
        .set("stawidth", d::int4(c.width))
        .set("stadistinct", d::float4(c.distinct));
    for n in 0..SLOTS {
        let slot = c.slots.get(n);
        let k = n + 1;
        b.set(&format!("stakind{k}"), d::int2(slot.map_or(0, |s| s.kind)))
            .set(&format!("staop{k}"), d::oid(slot.map_or(0, |s| s.op)))
            .set(&format!("stacoll{k}"), d::oid(slot.map_or(0, |s| s.collation)));
        if let Some(s) = slot {
            if !s.numbers.is_empty() {
                b.set(&format!("stanumbers{k}"), float4_array(&s.numbers));
            }
            if !s.values.is_empty() {
                b.set(&format!("stavalues{k}"), values_array(s));
            }
        }
    }
    b.finish()
}

fn pg_statistic(ctx: &ScanContext, rel: &dyn VirtualRelation) -> Result<Vec<Row>> {
    column_rows(ctx.env.snapshot()).into_iter().map(|(oid, c)| statistic_row(rel, oid, c)).collect()
}

/// The columns `pg_stats` and `pg_stats_ext_exprs` derive from the slots.
fn set_slot_columns(b: &mut RowBuilder, c: &ColumnStats) {
    b.set("null_frac", d::float4(c.null_frac))
        .set("avg_width", d::int4(c.width))
        .set("n_distinct", d::float4(c.distinct));
    for s in &c.slots {
        match s.kind {
            KIND_MCV => {
                b.set("most_common_vals", values_array(s)).set("most_common_freqs", float4_array(&s.numbers));
            }
            KIND_HISTOGRAM => {
                b.set("histogram_bounds", values_array(s));
            }
            KIND_CORRELATION => {
                if let Some(v) = s.numbers.first() {
                    b.set("correlation", d::float4(*v));
                }
            }
            KIND_MCELEM => {
                b.set("most_common_elems", values_array(s)).set("most_common_elem_freqs", float4_array(&s.numbers));
            }
            KIND_DECHIST => {
                b.set("elem_count_histogram", float4_array(&s.numbers));
            }
            _ => {}
        }
    }
}

/// A relation or index as `pg_stats` shows it: `(name, namespace, column names, privilege target)`.
struct Named<'a> {
    name: &'a str,
    namespace: Oid,
    table: Option<&'a Relation>,
}

fn schema_name(snap: &CatalogSnapshot, oid: Oid) -> String {
    snap.namespace(oid).map(|n| n.name.clone()).unwrap_or_default()
}

fn owner_name(snap: &CatalogSnapshot, oid: Oid) -> String {
    snap.indexes().roles.get(&oid).map(|r| r.name.clone()).unwrap_or_else(|| format!("unknown (OID={oid})"))
}

/// Match the effective row-security check of table reads, including FORCE and BYPASSRLS.
fn hidden_by_row_security(ctx: &ScanContext, graph: &RoleGraph, table: &Relation) -> Result<bool> {
    let user = ctx.env.current_user();
    if !table.row_security || ctx.env.snapshot().role(user).is_some_and(|r| r.superuser || r.bypass_rls) {
        return Ok(false);
    }
    Ok(table.force_row_security || !graph.has_privs_of_role(user, table.owner)?)
}

fn pg_stats(ctx: &ScanContext, rel: &dyn VirtualRelation) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let graph = RoleGraph::build(snap, ctx.env.database())?;
    let mut out = Vec::new();
    for (oid, c) in column_rows(snap) {
        let (named, attname) = if let Some(table) = snap.relation(oid) {
            let Some(column) = table.columns.iter().find(|a| a.attnum == c.attnum && !a.dropped) else { continue };
            (Named { name: &table.name, namespace: table.namespace, table: Some(table) }, column.name.clone())
        } else if let Some(index) = snap.index(oid) {
            let key = usize::try_from(c.attnum - 1).ok().and_then(|i| index.keys.get(i));
            let Some(attname) = key.map(|k| k.name.clone()) else { continue };
            (Named { name: &index.name, namespace: index.namespace, table: snap.relation(index.table) }, attname)
        } else {
            continue;
        };
        // An index has no ACL of its own: only its owner's members may read it.
        let readable = match snap.index(oid) {
            Some(index) => graph.has_privs_of_role(ctx.env.current_user(), index.owner)?,
            None => can_select_column(ctx.env, &graph, oid, c.attnum)?,
        };
        if !readable {
            continue;
        }
        if let Some(table) = named.table {
            if hidden_by_row_security(ctx, &graph, table)? {
                continue;
            }
        }
        let mut b = RowBuilder::new(rel.schema()?);
        b.set("schemaname", d::name(&schema_name(snap, named.namespace)))
            .set("tablename", d::name(named.name))
            .set("attname", d::name(&attname))
            .set("inherited", d::bool_(c.inherited));
        set_slot_columns(&mut b, c);
        for s in &c.slots {
            match s.kind {
                KIND_RANGE_LENGTH_HISTOGRAM => {
                    b.set("range_length_histogram", values_array(s));
                    if let Some(v) = s.numbers.first() {
                        b.set("range_empty_frac", d::float4(*v));
                    }
                }
                KIND_BOUNDS_HISTOGRAM => {
                    b.set("range_bounds_histogram", values_array(s));
                }
                _ => {}
            }
        }
        out.push(b.finish()?);
    }
    Ok(out)
}

fn sorted_objects(snap: &CatalogSnapshot) -> Vec<&StatisticExt> {
    let mut all: Vec<&StatisticExt> = snap.data().statistics_objects().collect();
    all.sort_by_key(|s| s.oid);
    all
}

fn pg_statistic_ext(ctx: &ScanContext, rel: &dyn VirtualRelation) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    for s in sorted_objects(ctx.env.snapshot()) {
        let mut b = RowBuilder::new(rel.schema()?);
        b.set("oid", d::oid(s.oid))
            .set("stxrelid", d::oid(s.relation))
            .set("stxname", d::name(&s.name))
            .set("stxnamespace", d::oid(s.namespace))
            .set("stxowner", d::oid(s.owner))
            .set("stxkeys", d::int2vector(&s.keys))
            .set("stxkind", d::char_array(&s.kinds));
        if let Some(target) = s.target {
            b.set("stxstattarget", d::int2(target));
        }
        if !s.exprs.is_empty() {
            b.set("stxexprs", expr_list(ctx.env, TextOwner::Relation(s.relation), &s.exprs));
        }
        out.push(b.finish()?);
    }
    Ok(out)
}

/// The type of each dimension of `data`'s MCV list: the key columns of `s`, then its expressions. A
/// key column missing from `table` counts as text.
fn mcv_dimension_types(table: Option<&Relation>, s: &StatisticExt, data: &ExtendedStats) -> Vec<TypeId> {
    let mut types: Vec<TypeId> = s
        .keys
        .iter()
        .map(|k| {
            table
                .and_then(|t| t.columns.iter().find(|c| c.attnum == *k))
                .map_or(TypeId::TEXT, |c| c.type_id)
        })
        .collect();
    for c in data.exprs.iter().flatten() {
        let slot = c.as_ref().and_then(|c| c.slots.first());
        types.push(TypeId::of(slot.map_or(TypeId::TEXT.oid, |s| s.value_type)));
    }
    types
}

/// The data ANALYZE stored for a statistics object, own rows before the inheritance tree.
fn data_of<'a>(snap: &'a CatalogSnapshot, s: &StatisticExt) -> Vec<&'a ExtendedStats> {
    let Some(stats) = snap.relation_stats(s.relation) else { return Vec::new() };
    stats.extended.iter().filter(|e| e.statistic == s.oid).collect()
}

fn pg_statistic_ext_data(ctx: &ScanContext, rel: &dyn VirtualRelation) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let statistic = super::lookup(relid::PG_STATISTIC);
    let mut out = Vec::new();
    for s in sorted_objects(snap) {
        for data in data_of(snap, s) {
            let mut b = RowBuilder::new(rel.schema()?);
            b.set("stxoid", d::oid(s.oid)).set("stxdinherit", d::bool_(data.inherited));
            if let Some(items) = &data.ndistinct {
                b.set("stxdndistinct", d::text(&ndistinct_text(items)));
            }
            if let Some(items) = &data.dependencies {
                b.set("stxddependencies", d::text(&dependencies_text(items)));
            }
            if let Some(items) = &data.mcv {
                let oids: Vec<Oid> = mcv_dimension_types(snap.relation(s.relation), s, data).iter().map(|t| t.oid).collect();
                let bytes = encode_mcv_list(&oids, items)
                    .map_err(|e| PgError::internal(format!("cannot encode the MCV list of statistics {}: {e}", s.oid)))?;
                b.set("stxdmcv", Datum::Bytea(bytes));
            }
            if let (Some(exprs), Some(pg_statistic)) = (&data.exprs, statistic) {
                let mut rows = Vec::with_capacity(exprs.len());
                for c in exprs {
                    rows.push(match c {
                        Some(c) => Datum::Record(statistic_row(pg_statistic, 0, c)?),
                        None => Datum::Null,
                    });
                }
                let rowtype = pg_statistic.schema()?.rowtype;
                b.set("stxdexpr", Datum::array(Array::from_vec(rowtype, rows)));
            }
            out.push(b.finish()?);
        }
    }
    Ok(out)
}

/// The table of `s` when the current user has the privileges of its owner.
fn readable_table<'a>(
    ctx: &ScanContext<'a>,
    graph: &RoleGraph,
    s: &StatisticExt,
) -> Result<Option<&'a Relation>> {
    let env = ctx.env;
    let Some(table) = env.snapshot().relation(s.relation) else { return Ok(None) };
    if !graph.has_privs_of_role(env.current_user(), table.owner)? {
        return Ok(None);
    }
    Ok((!hidden_by_row_security(ctx, graph, table)?).then_some(table))
}

fn identify(b: &mut RowBuilder, snap: &CatalogSnapshot, s: &StatisticExt, table: &Relation) {
    b.set("schemaname", d::name(&schema_name(snap, table.namespace)))
        .set("tablename", d::name(&table.name))
        .set("statistics_schemaname", d::name(&schema_name(snap, s.namespace)))
        .set("statistics_name", d::name(&s.name))
        .set("statistics_owner", d::name(&owner_name(snap, s.owner)));
}

fn pg_stats_ext(ctx: &ScanContext, rel: &dyn VirtualRelation) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let graph = RoleGraph::build(snap, ctx.env.database())?;
    let io = ctx.io_ctx();
    let mut out = Vec::new();
    for s in sorted_objects(snap) {
        let Some(table) = readable_table(ctx, &graph, s)? else { continue };
        let names: Vec<String> = s
            .keys
            .iter()
            .filter_map(|k| table.columns.iter().find(|c| c.attnum == *k).map(|c| c.name.clone()))
            .collect();
        let exprs = statistics_expressions(&ctx.env.for_listing(), s.oid)?.unwrap_or_default();
        for data in data_of(snap, s) {
            let mut b = RowBuilder::new(rel.schema()?);
            identify(&mut b, snap, s, table);
            b.set("attnames", d::name_array(&names))
                .set("kinds", d::char_array(&s.kinds))
                .set("inherited", d::bool_(data.inherited));
            if !exprs.is_empty() {
                b.set("exprs", d::text_array(&exprs));
            }
            if let Some(items) = &data.ndistinct {
                b.set("n_distinct", d::text(&ndistinct_text(items)));
            }
            if let Some(items) = &data.dependencies {
                b.set("dependencies", d::text(&dependencies_text(items)));
            }
            if let Some(items) = data.mcv.as_ref().filter(|items| !items.is_empty()) {
                let width = items[0].values.len();
                let mut types = mcv_dimension_types(Some(table), s, data);
                types.truncate(width);
                let mut values = Vec::new();
                let mut nulls = Vec::new();
                for item in items {
                    for (i, v) in item.values.iter().enumerate() {
                        nulls.push(Datum::Bool(v.is_null()));
                        values.push(if v.is_null() {
                            Datum::Null
                        } else {
                            let ty = types.get(i).copied().unwrap_or(TypeId::TEXT);
                            Datum::Text(pgarbor_types::io::output(&io, ty, v)?)
                        });
                    }
                }
                let count = i32::try_from(items.len()).unwrap_or(i32::MAX);
                let dims = vec![(count, 1), (i32::try_from(width).unwrap_or(i32::MAX), 1)];
                let matrix = |elem: TypeId, items: Vec<Datum>| {
                    Datum::array(Array { elem: elem.oid, dims: dims.clone(), items })
                };
                b.set("most_common_vals", matrix(TypeId::TEXT, values))
                    .set("most_common_val_nulls", matrix(TypeId::BOOL, nulls))
                    .set("most_common_freqs", float8_array(items.iter().map(|i| i.frequency)))
                    .set("most_common_base_freqs", float8_array(items.iter().map(|i| i.base_frequency)));
            }
            out.push(b.finish()?);
        }
    }
    Ok(out)
}

fn pg_stats_ext_exprs(ctx: &ScanContext, rel: &dyn VirtualRelation) -> Result<Vec<Row>> {
    let snap = ctx.env.snapshot();
    let graph = RoleGraph::build(snap, ctx.env.database())?;
    let mut out = Vec::new();
    for s in sorted_objects(snap) {
        let Some(exprs) = statistics_expressions(&ctx.env.for_listing(), s.oid)?.filter(|e| !e.is_empty()) else { continue };
        let Some(table) = readable_table(ctx, &graph, s)? else { continue };
        let mut datas: Vec<Option<&ExtendedStats>> = data_of(snap, s).into_iter().map(Some).collect();
        if datas.is_empty() {
            datas.push(None);
        }
        for data in datas {
            for (i, expr) in exprs.iter().enumerate() {
                let mut b = RowBuilder::new(rel.schema()?);
                identify(&mut b, snap, s, table);
                b.set("expr", d::text(expr));
                if let Some(data) = data {
                    b.set("inherited", d::bool_(data.inherited));
                    if let Some(Some(c)) = data.exprs.as_ref().and_then(|e| e.get(i)) {
                        set_slot_columns(&mut b, c);
                    }
                }
                out.push(b.finish()?);
            }
        }
    }
    Ok(out)
}
