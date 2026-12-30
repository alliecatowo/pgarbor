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

use pgarbor_catalog::errors::database_does_not_exist;
use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::{GeneratedKind, IndexMethod, Persistence, RelKind};
use pgarbor_catalog::vrel::{self, ScanContext, ScanRequest};
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::{builtin, CatalogEnv, CatalogSnapshot};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::{self, KeyColumn};
use pgarbor_types::physical::{
    btree_dedup_pages, btree_pages, needs_toast_table, stored_row, tuple_size, value_size, HeapLayout, StoredColumn, PAGE_SIZE,
};
use pgarbor_types::{oids, Datum, TypeId};

use crate::exec_session::ExecSessionInfo;
use crate::index_key::{index_prefix, rowid_of_entry_value};
use crate::index_method::query_scan;
use crate::context::SessionEnv;
use crate::heap_space::{stored_columns, Survey};
use crate::relsize_other_db::{load_other_database, with_loaded_database};
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{self, IndexDesc, TableDesc};

const GLOBAL_TABLESPACE: Oid = 1664;
const PG_READ_ALL_STATS: Oid = 3375;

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

/// The rows of the system catalog `oid` as they are produced now: the stored rows of a catalog that has
/// them, else what its virtual relation produces. Both `pg_relation_size` and `ANALYZE` read these.
pub(crate) fn produced_rows(ex: &mut Executor, oid: Oid) -> Result<Vec<vrel::Row>> {
    match crate::large_object::catalog_rows(&crate::large_object::AsOfStatement::latest(&*ex.cx.txn), oid)? {
        Some(rows) => Ok(rows),
        None => {
            let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
            let ctx = ScanContext { env: &ex.cx.se.env, session: &info, io_config: &ex.cx.se.io };
            vrel::scan(&ctx, oid, &ScanRequest::all())
        }
    }
}

/// A system catalog, whose rows are produced on demand. One that PGArbor has no rows for is empty.
fn catalog_pages(ex: &mut Executor, oid: Oid, indexes: Indexes, include_heap: bool) -> Result<Pages> {
    let Some(rel) = builtin::system_rel(oid).filter(|_| vrel::lookup(oid).is_some()) else {
        return Ok(Pages::default());
    };
    let rows = produced_rows(ex, oid)?;
    catalog_pages_from_rows(&ex.se().env, rel, &rows, indexes, include_heap)
}

fn catalog_pages_from_rows(
    env: &CatalogEnv,
    rel: &builtin::SystemRel,
    rows: &[vrel::Row],
    indexes: Indexes,
    include_heap: bool,
) -> Result<Pages> {
    let heap = if include_heap {
        let types: Vec<TypeId> = rel.columns.iter().map(|c| TypeId::of(c.type_oid)).collect();
        let mut layout = HeapLayout::new(100);
        for row in rows {
            layout.place(tuple_size(env, &types, row)?);
        }
        layout.pages()
    } else {
        0
    };
    let mut idx_pages = Vec::new();
    if !matches!(indexes, Indexes::None) {
        let entries = rows.len() as u64;
        for idx in pgarbor_catalog::system_objects::indexes().iter().filter(|i| i.table == rel.oid) {
            if matches!(indexes, Indexes::One(target) if target != idx.oid) {
                continue;
            }
            let mut total_bytes = 0u64;
            for row in rows {
                for key in &idx.keys {
                    if let Some(attnum) = key.column
                        && let Ok(col) = usize::try_from(attnum - 1)
                        && let Some(val) = row.get(col)
                        && !val.is_null()
                    {
                        total_bytes += value_size(env, key.type_id.oid, val)? as u64;
                    }
                }
            }
            let avg = usize::try_from(total_bytes / entries.max(1)).unwrap_or(usize::MAX);
            idx_pages.push((idx.oid, btree_pages(entries, avg)));
        }
    }
    Ok(Pages { heap, indexes: idx_pages, ..Pages::default() })
}

/// `pg_tablespace_size(name | oid)`: `pg_global` holds the shared catalogs, any other tablespace the relations that
/// are placed there, and the rest of a database when it is the default tablespace.
fn tablespace_size(ex: &mut Executor, args: &[Datum]) -> Result<Datum> {
    let snap = ex.cx.se.env.snapshot().clone();
    let space = match args.first() {
        Some(Datum::Oid(oid)) => snap.tablespace(*oid).ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_OBJECT, format!("tablespace with OID {oid} does not exist"))
        })?,
        Some(d) => {
            let name = d.as_str().ok_or_else(|| PgError::internal("tablespace name is not text"))?;
            snap.tablespace_by_name(name).ok_or_else(|| pgarbor_catalog::errors::tablespace_does_not_exist(name))?
        }
        None => return Err(PgError::internal("missing tablespace argument")),
    };
    let current = ex.cx.se.env.database();
    let home = snap.default_tablespace_of(current);
    if space.oid != home && !snap.may_create_in_tablespace(space, current, ex.cx.se.env.current_user())? {
        require_read_all_stats(ex, &format!("tablespace {}", space.name))?;
    }
    if space.oid == GLOBAL_TABLESPACE {
        // The cluster-wide catalogs live there.
        let mut total = 0u64;
        for &oid in vrel::pg_class::SHARED_CATALOGS {
            total += table_pages(ex, oid, Indexes::All, true)?.total();
        }
        return Ok(bytes(total));
    }
    let mut databases: Vec<(Oid, Oid)> = snap.indexes().databases.values().map(|d| (d.oid, d.tablespace)).collect();
    databases.sort_unstable();
    let mut total = 0u64;
    for (oid, db_home) in databases {
        if oid == current {
            total += database_space_pages(ex, &snap, space.oid, db_home)?;
            continue;
        }
        let loaded = load_other_database(ex, oid, db_home == space.oid, |data| {
            pgarbor_catalog::ddl::tablespace::holds_relations_in(data, space.oid)
        })?;
        if let Some((tree, version, data)) = loaded {
            total += with_loaded_database(ex, tree, version, data, |other_ex, other_snap| {
                database_space_pages(other_ex, other_snap, space.oid, db_home)
            })?;
        }
    }
    Ok(bytes(total))
}

/// The pages of database `snap` (whose default tablespace is `home`) that reside in `space_oid`.
fn database_space_pages(ex: &mut Executor, snap: &CatalogSnapshot, space_oid: Oid, home: Oid) -> Result<u64> {
    let mut total = if space_oid == home { database_pages(ex, snap)? } else { 0 };
    let data = snap.data();
    for r in data.relations.values().filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView)) {
        if r.tablespace == 0 && !data.indexes.values().any(|i| i.table == r.oid && i.tablespace != 0) {
            continue;
        }
        // The init forks of an unlogged relation are counted in `database_pages`, so they move with it.
        let pages = table_pages(ex, r.oid, Indexes::All, true)?;
        let init = init_fork(&ex.cx.se.env, r.oid) + toast_init_fork(ex, r.oid)?;
        let table = (r.tablespace, u64::from(pages.heap) + u64::from(pages.toast_total()) + init);
        let env = &ex.cx.se.env;
        let indexes = pages
            .indexes
            .iter()
            .map(|(i, n)| (data.indexes.get(i).map_or(0, |i| i.tablespace), u64::from(*n) + init_fork(env, *i)));
        for (at, pages) in std::iter::once(table).chain(indexes) {
            if space_oid == home && at != 0 && at != space_oid {
                total = total.saturating_sub(pages);
            } else if at == space_oid && space_oid != home {
                total += pages;
            }
        }
    }
    Ok(total)
}

/// 42501 unless the current user may see the statistics of `object`.
fn require_read_all_stats(ex: &Executor, object: &str) -> Result<()> {
    let env = &ex.cx.se.env;
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    let user = env.current_user();
    if graph.is_superuser(user) || graph.has_privs_of_role(user, PG_READ_ALL_STATS)? {
        return Ok(());
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for {object}")))
}

/// `pg_database_size(name | oid)`: every relation of the database, catalogs included.
fn database_size(ex: &mut Executor, args: &[Datum]) -> Result<Datum> {
    let snap = ex.cx.se.env.snapshot().clone();
    let db = match args.first() {
        Some(Datum::Oid(oid)) => snap.database(*oid).ok_or_else(|| {
            PgError::new(SqlState::UNDEFINED_OBJECT, format!("database with OID {oid} does not exist"))
        })?,
        Some(d) => {
            let name = d.as_str().ok_or_else(|| PgError::internal("database name is not text"))?;
            snap.database_by_name(name).ok_or_else(|| database_does_not_exist(name))?
        }
        None => return Err(PgError::internal("missing database argument")),
    };
    pgarbor_catalog::ddl::schema::check_database_size_access(&snap, db.oid, ex.cx.se.env.current_user())?;
    let pages = if db.oid == ex.cx.se.env.database() {
        database_pages(ex, &snap)?
    } else {
        let Some((tree, version, data)) = load_other_database(ex, db.oid, true, |_| true)? else {
            return Err(PgError::internal(format!("database {} could not be loaded", db.oid)));
        };
        with_loaded_database(ex, tree, version, data, database_pages)?
    };
    Ok(bytes(pages))
}

/// The pages of every relation of the current database, catalogs included.
fn database_pages(ex: &mut Executor, snap: &CatalogSnapshot) -> Result<u64> {
    let data = snap.data();
    // Sequences take one page each.
    let mut total = data.sequences.len() as u64;
    total += data.sequences.keys().map(|&oid| init_fork(&ex.cx.se.env, oid)).sum::<u64>();
    let tables = data.relations.values().filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView)).map(|r| r.oid);
    // Catalogs PGArbor does not materialize hold no rows here; asking for one of them alone is 0A000.
    let catalogs = builtin::SYSTEM_RELS
        .iter()
        .filter(|r| r.kind == b'r' && vrel::unsupported::UNSUPPORTED_RELATIONS.iter().all(|u| u.0 != r.oid))
        .map(|r| r.oid);
    for oid in tables.chain(catalogs) {
        total += table_pages(ex, oid, Indexes::All, true)?.total();
        total += toast_init_fork(ex, oid)? + indexes_init_forks(&ex.cx.se.env, oid);
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_index_sizing_skips_heap_layout_with_same_index_pages() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let sys_idx = pgarbor_catalog::system_objects::indexes()
            .iter()
            .find(|i| builtin::system_rel(i.table).is_some())
            .ok_or_else(|| PgError::internal("no system index found"))?;
        let rel = builtin::system_rel(sys_idx.table).ok_or_else(|| PgError::internal("missing system rel"))?;
        let row: vrel::Row = rel
            .columns
            .iter()
            .map(|c| match c.type_oid {
                26 => Datum::Oid(42),
                19 | 25 => Datum::Text("sample_name".into()),
                _ => Datum::Null,
            })
            .collect();
        let rows = vec![row];
        let full = catalog_pages_from_rows(&env, rel, &rows, Indexes::One(sys_idx.oid), true)?;
        let idx_only = catalog_pages_from_rows(&env, rel, &rows, Indexes::One(sys_idx.oid), false)?;
        assert!(full.heap >= 1);
        assert_eq!(full.indexes.len(), 1);
        assert_eq!(idx_only.heap, 0);
        assert_eq!(idx_only.indexes, full.indexes);
        let empty_full = catalog_pages_from_rows(&env, rel, &[], Indexes::All, true)?;
        let empty_idx = catalog_pages_from_rows(&env, rel, &[], Indexes::All, false)?;
        assert_eq!((empty_full.heap, empty_idx.heap), (0, 0));
        assert_eq!(empty_idx.indexes, empty_full.indexes);
        let all_full = catalog_pages_from_rows(&env, rel, &rows, Indexes::All, true)?;
        let all_idx = catalog_pages_from_rows(&env, rel, &rows, Indexes::All, false)?;
        assert_eq!(all_idx.heap, 0);
        assert_eq!(all_idx.indexes, all_full.indexes);
        Ok(())
    }
}
