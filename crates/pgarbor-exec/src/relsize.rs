//! Relation and database sizes (PG `utils/adt/dbsize.c`).
//!
//! PGArbor keeps rows in its own tree, shared between branches, so a relation has no file of its own to
//! measure. The size reported is the one PostgreSQL's pages would have for the rows the statement sees
//! (`pgarbor_types::physical`), with the space of dead rows and the pages VACUUM emptied
//! ([`crate::heap_space`]). The free-space and visibility maps are not counted.
//!
//! Every call reads the relation. System catalog indexes are not stored separately, so their page
//! counts are estimated from the catalog's produced rows with [`btree_pages`]. `pg_database_size`
//! leaves out the catalogs that are not materialized.
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Bound;

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::{GeneratedKind, IndexMethod, Persistence, RelKind};
use pgarbor_catalog::{builtin, CatalogEnv};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::physical::{btree_dedup_pages, needs_toast_table, stored_row, value_size, StoredColumn, PAGE_SIZE};
use pgarbor_types::{oids, Datum};

use crate::index_key::{index_prefix, rowid_of_entry_value};
use crate::index_method::query_scan;
use crate::context::SessionEnv;
use crate::heap_space::{stored_columns, Survey};
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{self, IndexDesc, TableDesc};

#[path = "relsize_db.rs"]
mod db;
pub(crate) use db::produced_rows;
use db::{catalog_pages, database_size, tablespace_size};

pub(crate) const NAMES: &[&str] =
    &["pg_relation_size", "pg_table_size", "pg_indexes_size", "pg_total_relation_size", "pg_database_size", "pg_tablespace_size"];

/// Pages of one table.
#[derive(Clone, Default)]
struct Pages {
    heap: u32,
    /// The TOAST table and its index.
    toast: (u32, u32),
    /// By index OID, in catalog order.
    indexes: Vec<(Oid, u32)>,
}

impl Pages {
    fn total(&self) -> u64 {
        u64::from(self.heap) + u64::from(self.toast_total()) + u64::from(self.index_total())
    }

    fn toast_total(&self) -> u32 {
        self.toast.0.saturating_add(self.toast.1)
    }

    fn index_total(&self) -> u32 {
        self.indexes.iter().fold(0, |sum, (_, pages)| sum.saturating_add(*pages))
    }
}

pub(crate) fn call(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    if name == "pg_database_size" {
        return database_size(ex, args);
    }
    if name == "pg_tablespace_size" {
        return tablespace_size(ex, args);
    }
    let oid = args.first().and_then(Datum::as_oid).ok_or_else(|| PgError::internal("missing relation argument"))?;
    // A missing relation is NULL whatever the fork name says.
    let Some((_, _, kind)) = ex.cx.se.env.snapshot().class_identity(oid) else {
        return Ok(Datum::Null);
    };
    let fork = match args.get(1).and_then(Datum::as_str) {
        None => "main",
        Some(fork @ ("main" | "fsm" | "vm" | "init")) => fork,
        Some(_) => {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid fork name")
                .with_hint("Valid fork names are \"main\", \"fsm\", \"vm\", and \"init\"."))
        }
    };
    if fork == "init" {
        return Ok(bytes(init_fork(&ex.cx.se.env, oid)));
    }
    if fork != "main" {
        return Ok(bytes(0));
    }
    // Measuring a table reads all its rows; with no index there is nothing to add up.
    let snapshot = ex.cx.se.env.snapshot();
    if name == "pg_indexes_size" && builtin::system_rel(oid).is_none() && snapshot.indexes_of(oid).is_empty() {
        return Ok(bytes(0));
    }
    let pages = match kind {
        // Only a table has indexes; every other kind is its main fork alone.
        RelKind::Index if name != "pg_indexes_size" => index_pages(ex, oid)?,
        RelKind::Sequence if name != "pg_indexes_size" => 1,
        RelKind::Table | RelKind::MatView => {
            let indexes = match name {
                "pg_relation_size" | "pg_table_size" => Indexes::None,
                _ => Indexes::All,
            };
            let include_heap = name != "pg_indexes_size" || builtin::system_rel(oid).is_none();
            let t = table_pages(ex, oid, indexes, include_heap)?;
            match name {
                "pg_relation_size" => t.heap,
                "pg_table_size" => t.heap.saturating_add(t.toast_total()),
                "pg_indexes_size" => t.index_total(),
                _ => t.heap.saturating_add(t.toast_total()).saturating_add(t.index_total()),
            }
        }
        RelKind::Toast => {
            let (table, index) = toast_owner_pages(ex, oid)?;
            match name {
                "pg_relation_size" | "pg_table_size" => table,
                "pg_indexes_size" => index,
                _ => table.saturating_add(index),
            }
        }
        _ => 0,
    };
    // Every size but `pg_relation_size` adds up all forks, and an unlogged relation has an init fork.
    let init = match name {
        "pg_relation_size" => 0,
        "pg_indexes_size" => indexes_init_forks(&ex.cx.se.env, oid),
        "pg_table_size" => init_fork(&ex.cx.se.env, oid) + toast_init_fork(ex, oid)?,
        _ => init_fork(&ex.cx.se.env, oid) + toast_init_fork(ex, oid)? + indexes_init_forks(&ex.cx.se.env, oid),
    };
    Ok(bytes(u64::from(pages) + init))
}

/// Pages of the init fork: what an unlogged relation is reset to after a crash. A heap's is empty,
/// an index's is that of an index without entries (`ambuildempty`).
fn init_fork(env: &CatalogEnv, oid: Oid) -> u64 {
    let snap = env.snapshot();
    if let Some(index) = snap.index(oid) {
        if !snap.relation(index.table).is_some_and(|t| t.persistence == Persistence::Unlogged) {
            return 0;
        }
        if pgarbor_catalog::index_am::vector_am_of(env, index.user_am).is_some() {
            return 1;
        }
        return match index.method {
            IndexMethod::Btree | IndexMethod::Gist | IndexMethod::Brin => 1,
            IndexMethod::Gin => 2,
            IndexMethod::SpGist => 3,
            IndexMethod::Hash => 4,
        };
    }
    u64::from(snap.sequence(oid).is_some_and(|s| s.persistence == Persistence::Unlogged))
}

fn indexes_init_forks(env: &CatalogEnv, table: Oid) -> u64 {
    env.snapshot().indexes_of(table).iter().map(|i| init_fork(env, i.oid)).sum()
}

/// The TOAST table of an unlogged table is unlogged too, and its index has an init fork of one page.
fn toast_init_fork(ex: &mut Executor, table: Oid) -> Result<u64> {
    if !ex.cx.se.env.snapshot().relation(table).is_some_and(|r| r.persistence == Persistence::Unlogged) {
        return Ok(0);
    }
    let td = tabledesc::build_table_desc(ex.se(), table)?;
    Ok(u64::from(has_toast_table(ex.se(), &td)?))
}

fn bytes(pages: u64) -> Datum {
    Datum::Int8(i64::try_from(pages.saturating_mul(PAGE_SIZE as u64)).unwrap_or(i64::MAX))
}

fn index_pages(ex: &mut Executor, oid: Oid) -> Result<u32> {
    let Some((table, valid)) = ex.cx.se.env.snapshot().index(oid).map(|i| (i.table, i.valid)) else {
        let Some(sys_idx) = pgarbor_catalog::system_objects::index(oid) else {
            return Ok(0);
        };
        let pages = catalog_pages(ex, sys_idx.table, Indexes::One(oid), false)?;
        return Ok(pages.indexes.iter().find_map(|(i, p)| (*i == oid).then_some(*p)).unwrap_or(0));
    };
    if !valid {
        // What the last build recorded; one that failed left an empty file.
        let stats = ex.cx.se.env.snapshot().relation_stats(table);
        let recorded = stats.and_then(|s| s.indexes.iter().find(|i| i.index == oid)).map_or(0, |i| i.pages);
        return Ok(u32::try_from(recorded).unwrap_or(0));
    }
    if ex.cx.se.env.snapshot().relation(table).is_some_and(|r| r.kind == RelKind::Toast) {
        return Ok(toast_owner_pages(ex, table)?.1);
    }
    let pages = table_pages(ex, table, Indexes::One(oid), true)?;
    pages
        .indexes
        .iter()
        .find_map(|(index, pages)| (*index == oid).then_some(*pages))
        .ok_or_else(|| PgError::internal(format!("index {oid} is missing from its table")))
}

/// Pages of the TOAST table `toast` and of its index.
fn toast_owner_pages(ex: &mut Executor, toast: Oid) -> Result<(u32, u32)> {
    let owner = ex.cx.se.env.snapshot().toast_owner(toast).map(|r| r.oid);
    let owner = owner.ok_or_else(|| PgError::internal(format!("TOAST table {toast} has no owner")))?;
    if owner < FIRST_NORMAL_OID {
        // No value of a catalog is stored out of line: the table is empty, and its index has its first page.
        return Ok((0, 1));
    }
    Ok(table_pages(ex, owner, Indexes::None, true)?.toast)
}

/// Whether the table has a TOAST table. One made before those were recorded, or a temporary one, still
/// has its space.
pub(crate) fn has_toast_table(se: &SessionEnv, td: &TableDesc) -> Result<bool> {
    if se.env.snapshot().relation(td.oid).is_some_and(|r| r.toast.is_some()) {
        return Ok(true);
    }
    let live = td.live_cols().filter(|c| c.generated != Some(GeneratedKind::Virtual));
    needs_toast_table(&se.env, &live.map(StoredColumn::from).collect::<Vec<_>>())
}

/// The indexes a size includes. Only those are measured: that evaluates their expressions and predicates.
#[derive(Clone, Copy)]
enum Indexes {
    None,
    One(Oid),
    All,
}

/// The pages of a table's main fork.
pub(crate) fn heap_pages(ex: &mut Executor, oid: Oid) -> Result<u32> {
    Ok(table_pages(ex, oid, Indexes::None, true)?.heap)
}

fn table_pages(ex: &mut Executor, oid: Oid, indexes: Indexes, include_heap: bool) -> Result<Pages> {
    if builtin::system_rel(oid).is_some() {
        return catalog_pages(ex, oid, indexes, include_heap);
    }
    let td = tabledesc::build_table_desc(ex.se(), oid)?;
    let columns = stored_columns(&td);
    let has_toast = has_toast_table(ex.se(), &td)?;
    let mut survey = Survey::open(ex.cx, &td, 0)?;
    let measured: Vec<usize> = (0..td.indexes.len())
        .filter(|&i| match indexes {
            Indexes::None => false,
            Indexes::One(index) => td.indexes[i].oid == index,
            Indexes::All => true,
        })
        .collect();
    // Entries and total key bytes of each measured index.
    let mut keys = vec![(0u64, 0u64); measured.len()];
    let stored = measured.iter().map(|&i| stored_entries(ex, &td.indexes[i])).collect::<Result<Vec<_>>>()?;
    // Entries of each key, for the indexes that deduplicate.
    let mut groups: Vec<Option<HashMap<u64, u64>>> =
        measured.iter().map(|&i| deduplicates(&ex.se().env, &td.indexes[i]).then(HashMap::new)).collect();
    let mut cursor = HeapCursor::by_rowid(oid);
    let mut ticks = 0u32;
    while let Some((rowid, version, row)) = cursor.next_version(ex, &td, None)? {
        ex.tick(&mut ticks)?;
        let written = crate::toast::columns_as_written(&columns, &cursor.long_values);
        let (size, external) = stored_row(&ex.se().env, &written, &row)?;
        survey.row(ex.cx, rowid, &version, size, &external)?;
        for (((&i, total), stored), groups) in measured.iter().zip(&mut keys).zip(&stored).zip(&mut groups) {
            let idx = &td.indexes[i];
            let entries = stored.as_ref().and_then(|s| s.get(&rowid));
            // A partial index has the rows that have an entry. BRIN has no entry per row.
            if idx.predicate.is_none() || stored.is_none() || entries.is_some() {
                let size = entry_size(&ex.se().env, idx, &row, entries.map_or(&[], Vec::as_slice))?;
                *total = (total.0 + 1, total.1 + size);
                if let Some(groups) = groups {
                    let key = key_hash(&ex.se().env, idx, &row, entries.map(Vec::as_slice))?;
                    *groups.entry(key).or_default() += 1;
                }
            }
        }
    }
    let space = survey.finish(ex.cx)?;
    let indexes = measured.iter().zip(&keys).zip(&groups).map(|((&i, (entries, size)), groups)| {
        let idx = &td.indexes[i];
        let average = usize::try_from(size / (*entries).max(1)).unwrap_or(usize::MAX);
        if let Some(cat_idx) = ex.se().env.snapshot().index(idx.oid)
            && let Some(am) = pgarbor_catalog::index_am::vector_am_of(&ex.se().env, cat_idx.user_am) {
                let m = pgarbor_catalog::index_am::int_option(&cat_idx.options, "m", 16).clamp(2, 100) as usize;
                let lists = pgarbor_catalog::index_am::int_option(&cat_idx.options, "lists", 100).clamp(1, 32_768) as usize;
                let pages = pgarbor_catalog::model::stats::vector_index_pages(
                    am == pgarbor_catalog::index_am::VectorAm::Hnsw,
                    *entries,
                    average,
                    m,
                    lists,
                );
                return Ok((idx.oid, u32::try_from(pages).unwrap_or(1)));
            }
        let groups = groups.as_ref().map(|g| g.values().copied().collect::<Vec<_>>());
        Ok((idx.oid, space.index_pages(ex.cx, idx, *entries, average, groups.as_deref())?))
    });
    Ok(Pages {
        heap: space.pages,
        toast: if has_toast { space.toast_pages() } else { (0, 0) },
        indexes: indexes.collect::<Result<_>>()?,
    })
}

/// Whether building `idx` merges equal keys into posting lists (PG `_bt_load`, `_bt_allequalimage`): a btree that
/// is not unique, has no INCLUDE columns, keeps `deduplicate_items` on, and whose key types are equal only when
/// their bytes are.
pub(crate) fn deduplicates(env: &CatalogEnv, idx: &IndexDesc) -> bool {
    let off = idx.options.iter().any(|o| o == "deduplicate_items=false" || o == "deduplicate_items=off");
    let image = |col: &KeyColumn| {
        let mut oid = col.ty.oid;
        while let Some(domain) = env.type_info(oid).filter(|t| t.is_domain() && t.basetype != oid) {
            oid = domain.basetype;
        }
        let equal_bytes = matches!(
            oid,
            oids::BOOL | oids::INT2 | oids::INT4 | oids::INT8 | oids::OID | oids::DATE | oids::TIME
                | oids::TIMESTAMP | oids::TIMESTAMPTZ | oids::TEXT | oids::VARCHAR | oids::BPCHAR | oids::NAME
                | oids::BYTEA | oids::UUID
        );
        equal_bytes && !env.collation_info(col.collation).is_some_and(|c| !c.deterministic)
    };
    idx.method == IndexMethod::Btree && !idx.unique && !idx.without_overlaps && idx.include.is_empty() && !off
        && idx.key_cols.iter().all(image)
}

/// Pages of the btree just built, where it deduplicates: counted from its entries, which hold equal keys together.
pub(crate) fn dedup_build_pages(ex: &mut Executor, idx: &IndexDesc, key_size: usize) -> Result<Option<u32>> {
    if !deduplicates(&ex.se().env, idx) {
        return Ok(None);
    }
    let prefix = index_prefix(idx.oid);
    let end = prefix_upper_bound(&prefix);
    let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut groups: HashMap<u64, u64> = HashMap::new();
    for (key, _) in query_scan(ex, Bound::Included(&prefix), upper, usize::MAX)? {
        let entry = [key.get(prefix.len()..).unwrap_or_default().to_vec()];
        let hash = key_hash(&ex.se().env, idx, &[], Some(&entry))?;
        *groups.entry(hash).or_default() += 1;
    }
    Ok((!groups.is_empty()).then(|| btree_dedup_pages(groups.into_values(), key_size)))
}

/// A hash of the key that `row` has in `idx`: of its stored entry where there is one, without the row id.
pub(crate) fn key_hash(env: &CatalogEnv, idx: &IndexDesc, row: &[Datum], entries: Option<&[Vec<u8>]>) -> Result<u64> {
    let mut hasher = std::hash::DefaultHasher::new();
    if let Some(entry) = entries.and_then(<[_]>::first) {
        // The types of a deduplicating index say where each value ends; what follows the last is the row id.
        let mut end = 0;
        for col in &idx.key_cols {
            end += stored_value_size(env, col, entry.get(end..).unwrap_or_default(), 8).1;
        }
        entry.get(..end).hash(&mut hasher);
    } else {
        for (key, col) in idx.keys.iter().zip(&idx.key_cols) {
            let at = key.column.and_then(|a| usize::try_from(a - 1).ok());
            let value = at.and_then(|i| row.get(i)).unwrap_or(&Datum::Null);
            let mut encoded = Vec::new();
            if !value.is_null() {
                keycodec::encode_value(env, col, value, &mut encoded)?;
            }
            encoded.hash(&mut hasher);
        }
    }
    Ok(hasher.finish())
}

/// The entries of one index by rowid, each without the index OID.
type Entries = HashMap<u64, Vec<Vec<u8>>>;

/// The stored entries of an index with an expression or a predicate. Measuring must not run either:
/// the functions they call may have been replaced since the entries were made.
fn stored_entries(ex: &mut Executor, idx: &IndexDesc) -> Result<Option<Entries>> {
    let computed = idx.predicate.is_some() || idx.keys.iter().any(|k| k.expr.is_some());
    if !computed || idx.method == IndexMethod::Brin {
        return Ok(None);
    }
    let prefix = index_prefix(idx.oid);
    let end = prefix_upper_bound(&prefix);
    let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut entries = Entries::new();
    for (key, value) in query_scan(ex, Bound::Included(&prefix), upper, usize::MAX)? {
        let key = key.get(prefix.len()..).unwrap_or_default().to_vec();
        entries.entry(rowid_of_entry_value(&value)?).or_default().push(key);
    }
    Ok(Some(entries))
}

/// Bytes of the values `row` contributes to `idx`. A column is read from the row, an expression's
/// value from the row's `entries`.
fn entry_size(env: &CatalogEnv, idx: &IndexDesc, row: &[Datum], entries: &[Vec<u8>]) -> Result<u64> {
    let column = |attnum: Option<i16>| {
        let at = attnum.and_then(|a| usize::try_from(a - 1).ok());
        at.and_then(|i| row.get(i)).unwrap_or(&Datum::Null)
    };
    let mut size = 0;
    for key in &idx.include {
        let value = column(key.column);
        if !value.is_null() {
            size += value_size(env, key.ty.oid, value)? as u64;
        }
    }
    // A btree entry holds the key columns one after another (`index_key`).
    let mut rest = entries.first().map_or(&[][..], Vec::as_slice);
    for (i, (key, col)) in idx.keys.iter().zip(&idx.key_cols).enumerate() {
        let is_vector_idx = env
            .snapshot()
            .index(idx.oid)
            .is_some_and(|ci| pgarbor_catalog::index_am::vector_am_of(env, ci.user_am).is_some());
        let value = key.expr.is_none().then(|| column(key.column));
        if let Some(value) = value.filter(|v| !v.is_null()) {
            if is_vector_idx
                && let Datum::Text(t) = value
                    && let Some(bytes) = pgarbor_types::contrib::vector::indexed_byte_size(t) {
                        size += bytes as u64;
                        continue;
                    }
            size += value_size(env, key.ty.oid, value)? as u64;
        }
        if idx.method == IndexMethod::Btree {
            match value {
                Some(value) => {
                    let mut encoded = Vec::new();
                    if !entries.is_empty() {
                        keycodec::encode_value(env, col, value, &mut encoded)?;
                    }
                    rest = rest.get(encoded.len()..).unwrap_or_default();
                }
                None => {
                    let suffix = if idx.unique { 0 } else { 8 };
                    let (bytes, encoded) = stored_value_size(env, col, rest, suffix);
                    size += bytes;
                    rest = rest.get(encoded..).unwrap_or_default();
                }
            }
        } else if value.is_none() {
            // Other methods keep items: `[column][item][rowid]`. GiST, SP-GiST and BRIN keep none that
            // tells the size, so the type's own width stands for it.
            size += if matches!(idx.rules.get(i), Some(KeyRule::Scan) | None) || idx.method == IndexMethod::Brin {
                env.type_info(key.ty.oid).and_then(|t| u64::try_from(t.len).ok()).unwrap_or(32)
            } else {
                let items = entries.iter().filter(|e| e.first().is_some_and(|&c| usize::from(c) == i));
                items.map(|e| e.len().saturating_sub(9) as u64).sum()
            };
        }
    }
    Ok(size)
}

use pgarbor_types::context::TypeEnv;

/// Size of the value a btree entry starts with, and the bytes its encoding takes (`keycodec`). Exact for
/// fixed-width types and strings. Another type's encoding does not say where it ends: it is taken to
/// reach the rowid `suffix`, and to be about as long as the value.
fn stored_value_size(env: &CatalogEnv, col: &KeyColumn, entry: &[u8], suffix: usize) -> (u64, usize) {
    // The NULL tags are never inverted and hold no bytes.
    if entry.first() != Some(&0x80) {
        return (0, entry.len().min(1));
    }
    let mut oid = col.ty.oid;
    while let Some(domain) = env.type_info(oid).filter(|t| t.is_domain() && t.basetype != oid) {
        oid = domain.basetype;
    }
    if matches!(oid, oids::TEXT | oids::VARCHAR | oids::BPCHAR | oids::BYTEA | oids::NAME | oids::UNKNOWN) {
        let invert = if col.desc { 0xFF } else { 0 };
        let (mut at, mut len) = (1, 0u64);
        while let Some(byte) = entry.get(at).map(|b| b ^ invert) {
            if byte == 0 {
                // `00 01` ends the string, `00 FF` is a zero byte of it.
                let escaped = entry.get(at + 1).map(|b| b ^ invert) == Some(0xFF);
                at += 2;
                if !escaped {
                    break;
                }
            } else {
                at += 1;
            }
            len += 1;
        }
        return (if oid == oids::NAME { 64 } else { len + 4 }, at);
    }
    match env.type_info(oid).and_then(|t| usize::try_from(t.len).ok()) {
        Some(width) => (width as u64, 1 + width),
        None => {
            let body = entry.len().saturating_sub(1 + suffix);
            (body as u64, 1 + body)
        }
    }
}
