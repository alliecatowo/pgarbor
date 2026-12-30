//! [`TableDesc`]: everything the executor needs to know about ONE table, derived from the catalog
//! snapshot once per statement and cached in `StmtState::tables` (lease EXE-01).
//!
//! The catalog model (`pgarbor_catalog::Relation`, `Index`, `Constraint`) stores expressions as TEXT;
//! DML needs bound, executable expressions (partial-index predicates, expression-index keys, CHECK
//! bodies) and decoded defaults, so this module binds them once and keeps the result.
//!
//! ## Building (`table_desc`)
//! `table_desc(cx, oid)`: cache hit -> clone the `Rc`. Otherwise read `cx.se.env.snapshot()`:
//! * `relation(oid)` -> `ColDesc` per attnum slot (dropped columns included, index = attnum - 1).
//!   `missing` = the column's `missing_value` text parsed with `io::input(column type)` (ADD COLUMN
//!   fast default: stored rows written before the column existed have fewer values);
//! * `indexes_of(oid)` -> every `valid` btree `Index` as [`IndexDesc`], PRIMARY KEY first, then unique,
//!   then others, each group by OID. Expression keys / predicates are bound with [`bind_stored_text`]
//!   (+ [`columns_to_input_refs`]) so they evaluate over a full table row; `label` of an expression
//!   key is its SQL text as PG prints it (`Key (lower(name))=(x)`, `Key ((1))=(1)`), of a column key the
//!   column name;
//! * `constraints_of(oid)`: `Check` (enforced, `validated` flag kept) -> [`CheckDesc`] bound the same
//!   way; `ForeignKey` where `table == oid` -> `fks_out`; `foreign_keys_referencing(oid)` -> `fks_in`
//!   (names resolved through the snapshot; NOT ENFORCED constraints omitted);
//! * non-btree indexes and invalid indexes (`valid == false`) are skipped for maintenance.
//!   Errors: unknown OID or a non-table relation kind -> XX000 `cache lookup failed for relation N`
//!   (`error::relation_vanished`).

#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use pgarbor_catalog::index_am::KeyRule;
use pgarbor_catalog::model::{FkAction, FkMatch, GeneratedKind, IdentityKind, IndexMethod, RelKind};
use pgarbor_catalog::persist::CatalogVersion;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, OpRef};
use pgarbor_types::anon_record::RecordShapes;
use pgarbor_types::context::IoConfig;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::physical::StoredColumn;
use pgarbor_types::varlena::Compression;
use pgarbor_types::{enum_type, Datum, TypeId};
use pgarbor_catalog::index_am::KeyCheck;

use crate::context::{ExecContext, SessionEnv};


/// One attribute slot of a table.
// CONTRACT
#[derive(Clone, Debug)]
pub struct ColDesc {
    pub attnum: i16,
    pub name: String,
    pub ty: TypeId,
    pub not_null: bool,
    pub dropped: bool,
    pub generated: Option<GeneratedKind>,
    pub identity: Option<IdentityKind>,
    /// Value to use when a stored row has no slot for this column (module docs); `None` = NULL.
    pub missing: Option<Datum>,
    /// `attstorage`, `None` for that of the type.
    pub storage: Option<u8>,
    /// `attcompression`, `None` for `default_toast_compression`.
    pub compression: Option<Compression>,
    /// `attcollation`.
    pub collation: Oid,
}

impl From<&ColDesc> for StoredColumn {
    fn from(c: &ColDesc) -> StoredColumn {
        StoredColumn { ty: c.ty, storage: c.storage, compression: c.compression.unwrap_or_default(), compressed: false, pinned: false, toast_target: None }
    }
}

/// One key column of an index.
// CONTRACT
#[derive(Clone, Debug)]
pub struct IdxKeyDesc {
    /// Table attnum of a plain column key.
    pub column: Option<i16>,
    /// Bound expression key over the full table row (`InputRef(attnum-1)`), for expression indexes.
    pub expr: Option<BoundExpr>,
    pub ty: TypeId,
    pub descending: bool,
    pub nulls_first: bool,
    /// Text for `Key (...)` details: column name or stored expression text.
    pub label: String,
}

/// An index as seen by DML.
// CONTRACT
#[derive(Clone, Debug)]
pub struct IndexDesc {
    pub oid: Oid,
    pub name: String,
    /// Queries use it; otherwise a concurrent build is not done with it (`index_unfinished`).
    pub valid: bool,
    /// Equal keys are the same key of the index. Not set for `WITHOUT OVERLAPS`, whose operators are in
    /// `exclusion`.
    pub unique: bool,
    /// The constraint is a key with `WITHOUT OVERLAPS`.
    pub without_overlaps: bool,
    pub primary: bool,
    /// Backs a DEFERRABLE constraint: a duplicate key is accepted and rechecked later
    /// (`index_maint`, "Deferrable unique indexes").
    pub deferrable: bool,
    pub nulls_not_distinct: bool,
    /// Key columns only (INCLUDE columns are not part of the key).
    pub keys: Vec<IdxKeyDesc>,
    /// INCLUDE columns (plain table columns), stored beside the key of a btree entry (`index_key`).
    pub include: Vec<IdxKeyDesc>,
    /// `keycodec` description parallel to `keys` (`ty`, `desc`, `nulls_first`).
    pub key_cols: Vec<KeyColumn>,
    /// Partial index predicate over the full table row; rows for which it is not TRUE have no entry.
    pub predicate: Option<BoundExpr>,
    /// The constraint this index backs (PK / UNIQUE): `(oid, name)`. Errors report the CONSTRAINT
    /// name when present, else the index name.
    pub constraint: Option<(Oid, String)>,
    /// Access method. `index_key` describes btree data, `index_method` all other data.
    pub method: IndexMethod,
    /// How entries are made from each key, parallel to `keys` (`pgarbor_catalog::index_am`).
    pub rules: Vec<KeyRule>,
    /// Parameters of the operator class of each key, `name=value`, parallel to `keys`; empty when no key
    /// has any.
    pub key_options: Vec<Vec<String>>,
    /// Support function 1 of the user operator class of each key whose rule calls it (`Compared`,
    /// `HashBy`), parallel to `keys`.
    pub support: Vec<Option<OpRef>>,
    /// Keys each operator class refuses, parallel to `keys`; empty when none does.
    pub checks: Vec<Option<KeyCheck>>,
    /// Whether the entries of a GiST or SP-GiST index hold the value of each key, parallel to `keys`
    /// (`index_am::returnable`); empty for other methods.
    pub returned: Vec<bool>,
    /// Storage parameters, `name=value`.
    pub options: Vec<String>,
    /// Operators of the exclusion constraint this index backs, parallel to `keys`; else empty.
    pub exclusion: Vec<OpRef>,
    /// [`Index::stale_keys`]: the entries must not be read or written until the index is rebuilt.
    pub stale: Option<&'static str>,
}

impl IndexDesc {
    /// Refuse to use entries that an older PGArbor encoded differently.
    pub fn check_usable(&self) -> Result<()> {
        let Some(keys) = self.stale else {
            return Ok(());
        };
        let name = pgarbor_types::text::format::quote_identifier(&self.name)?;
        Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("index \"{}\" holds {keys} keys of an older PGArbor and has to be rebuilt", self.name),
        )
        .with_hint(format!("Run REINDEX INDEX {name}.")))
    }

    /// Name PG reports in unique violations: the constraint name if the index backs one, else the
    /// index name.
    pub fn violation_name(&self) -> &str {
        self.constraint.as_ref().map(|c| c.1.as_str()).unwrap_or(&self.name)
    }
}

/// A CHECK constraint.
// CONTRACT
#[derive(Clone, Debug)]
pub struct CheckDesc {
    pub oid: Oid,
    pub name: String,
    /// Boolean expression over the full table row (`InputRef(attnum-1)`). A row passes when the
    /// result is TRUE or NULL (`logic::check_passes`).
    pub expr: BoundExpr,
    /// `NOT VALID` constraints are still enforced for NEW rows but not validated against old ones.
    pub validated: bool,
}

/// A foreign-key constraint (either side).
// CONTRACT
#[derive(Clone, Debug)]
pub struct FkDesc {
    pub oid: Oid,
    pub name: String,
    pub fk_table: Oid,
    pub fk_schema: String,
    pub fk_table_name: String,
    /// Referencing columns (attnums of the FK table).
    pub cols: Vec<i16>,
    pub ref_table: Oid,
    pub ref_schema: String,
    pub ref_table_name: String,
    /// Referenced columns (attnums of the referenced table), same length as `cols`.
    pub ref_cols: Vec<i16>,
    /// The unique index of the referenced table that backs the key.
    pub ref_index: Oid,
    pub on_update: FkAction,
    pub on_delete: FkAction,
    pub match_type: FkMatch,
    pub deferrable: bool,
    pub initially_deferred: bool,
    pub validated: bool,
    /// `ON DELETE SET NULL/DEFAULT (cols)`: subset of `cols` to reset (empty = all).
    pub delete_set_columns: Vec<i16>,
    /// The last column of either side is a `PERIOD`: the referenced rows together cover it.
    pub period: bool,
}

/// Everything DML needs to know about a table (module docs).
// CONTRACT
#[derive(Clone, Debug)]
pub struct TableDesc {
    pub oid: Oid,
    pub schema: String,
    pub name: String,
    pub kind: RelKind,
    /// By attnum - 1, dropped slots included.
    pub cols: Vec<ColDesc>,
    /// The valid ones.
    pub indexes: Vec<IndexDesc>,
    /// The indexes a concurrent build is at work on that writers must keep up to date already
    /// (`index_unfinished`). Queries and foreign keys cannot use them.
    pub unfinished: Vec<IndexDesc>,
    pub checks: Vec<CheckDesc>,
    /// NOT NULL VIRTUAL generated columns as (slot, generation expression over the full row): stored
    /// as NULL, so NOT NULL is enforced against the computed value (PG `ExecConstraints`).
    pub virtual_not_null: Vec<(usize, BoundExpr)>,
    /// Stored generation expressions of this storage relation, indexed by attribute number.
    pub stored_generated: Vec<(i16, BoundExpr)>,
    /// FKs where this table is the referencing side.
    pub fks_out: Vec<FkDesc>,
    /// FKs where this table is the referenced side.
    pub fks_in: Vec<FkDesc>,
    /// Set when enum labels were renamed after the transaction's snapshot.
    pub renamed_labels: Option<Rc<RenamedLabels>>,
    /// The `toast_tuple_target` storage parameter.
    pub toast_target: Option<u16>,
    /// Bytes the `fillfactor` storage parameter keeps free on each heap page.
    pub fill_reserve: u32,
}

/// PG stores the OID of an enum label, so that a renamed one has its new name in every row at once. Rows here store
/// the name, and those that an older snapshot shows still have the old one.
#[derive(Debug)]
pub struct RenamedLabels {
    env: CatalogEnv,
    /// (type, old name, new name)
    labels: Vec<(Oid, String, String)>,
}

impl RenamedLabels {
    pub(super) fn of(env: &CatalogEnv) -> Option<Rc<RenamedLabels>> {
        let labels = env.renamed_labels();
        (!labels.is_empty()).then(|| Rc::new(RenamedLabels { env: env.clone(), labels }))
    }

    /// Give the values of `row`, a decoded row of `td` written by `xmin`, the names of now. A version that
    /// the transaction's snapshot does not show was written with them.
    pub(crate) fn apply(&self, td: &TableDesc, xmin: u64, row: &mut [Datum]) -> Result<()> {
        if !self.env.snapshot_shows(xmin) {
            return Ok(());
        }
        for (value, col) in row.iter_mut().zip(&td.cols).filter(|(_, col)| !col.dropped) {
            // One label may take the name another gave up, so all change at once: first to names that no
            // label can have, then to their new ones.
            let held = |at: usize| format!("\0{at}");
            for (at, (ty, old, _)) in self.labels.iter().enumerate() {
                enum_type::rename_stored_label(&self.env, col.ty.oid, *ty, old, &held(at), value)?;
            }
            for (at, (ty, _, new)) in self.labels.iter().enumerate() {
                enum_type::rename_stored_label(&self.env, col.ty.oid, *ty, &held(at), new, value)?;
            }
        }
        Ok(())
    }
}

impl TableDesc {
    /// Number of attribute slots (dropped included).
    pub fn ncols(&self) -> usize {
        self.cols.len()
    }
    pub fn col(&self, attnum: i16) -> Option<&ColDesc> {
        if attnum < 1 {
            return None;
        }
        self.cols.get(attnum as usize - 1)
    }
    pub fn col_by_name(&self, name: &str) -> Option<&ColDesc> {
        self.cols.iter().find(|c| !c.dropped && c.name == name)
    }
    pub fn live_cols(&self) -> impl Iterator<Item = &ColDesc> {
        self.cols.iter().filter(|c| !c.dropped)
    }
    /// Column types by slot (dropped = `TypeId::of(0)`), what `TableRef::col_types` carries.
    pub fn col_types(&self) -> Vec<TypeId> {
        self.cols.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.ty }).collect()
    }
    pub fn index(&self, oid: Oid) -> Option<&IndexDesc> {
        self.indexes.iter().find(|i| i.oid == oid)
    }
    /// Whether `new` has another key than `old` for foreign keys and row locks (PG
    /// `INDEX_ATTR_BITMAP_KEY`): the key columns of every unique index without expressions or predicate.
    pub(crate) fn key_changed(&self, old: &[Datum], new: &[Datum]) -> bool {
        self.key_columns().any(|c| usize::try_from(c - 1).is_ok_and(|i| old.get(i) != new.get(i)))
    }

    /// The columns [`TableDesc::key_changed`] compares.
    pub(crate) fn key_columns(&self) -> impl Iterator<Item = i16> {
        self.unique_indexes()
            .filter(|idx| idx.predicate.is_none() && idx.keys.iter().all(|k| k.expr.is_none()))
            .flat_map(|idx| idx.keys.iter().filter_map(|k| k.column))
    }

    pub fn unique_indexes(&self) -> impl Iterator<Item = &IndexDesc> {
        self.indexes.iter().filter(|i| i.unique || i.without_overlaps)
    }
    pub fn primary_index(&self) -> Option<&IndexDesc> {
        self.indexes.iter().find(|i| i.primary)
    }
    /// `DescCol`s for `error::row_description`.
    pub fn desc_cols(&self) -> Vec<crate::error::DescCol> {
        self.cols
            .iter()
            .map(|c| crate::error::DescCol {
                ty: c.ty,
                dropped: c.dropped,
                virtual_generated: matches!(c.generated, Some(GeneratedKind::Virtual)),
            })
            .collect()
    }

    /// Complete a decoded stored row to exactly `ncols()` values: truncate surplus values, then fill
    /// missing trailing slots with the column's `missing` value (NULL if none); dropped slots are
    /// always NULL.
    pub fn complete_row(&self, mut row: Vec<Datum>) -> Vec<Datum> {
        row.truncate(self.cols.len());
        for i in row.len()..self.cols.len() {
            let c = &self.cols[i];
            row.push(if c.dropped { Datum::Null } else { c.missing.clone().unwrap_or(Datum::Null) });
        }
        for (i, c) in self.cols.iter().enumerate() {
            if c.dropped {
                row[i] = Datum::Null;
            }
        }
        row
    }
}

const TABLE_DESC_CACHE_MAX: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TableDescCacheKey {
    scope_id: usize,
    catalog_version: CatalogVersion,
    io_hash: u64,
    database_oid: Oid,
    search_path_hash: u64,
    current_user: Oid,
    temp_namespace: Option<Oid>,
    rel_oid: Oid,
}

struct TableDescCacheEntry {
    owner: Weak<RecordShapes>,
    io: IoConfig,
    search_path: Vec<Oid>,
    desc: Rc<TableDesc>,
}

struct TableDescCache {
    map: HashMap<TableDescCacheKey, TableDescCacheEntry>,
    order: VecDeque<TableDescCacheKey>,
    #[cfg(test)]
    hits: Cell<u64>,
    #[cfg(test)]
    misses: Cell<u64>,
}

impl TableDescCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            #[cfg(test)]
            hits: Cell::new(0),
            #[cfg(test)]
            misses: Cell::new(0),
        }
    }

    fn get(
        &self,
        key: &TableDescCacheKey,
        shapes: &Arc<RecordShapes>,
        io: &IoConfig,
        search_path: &[Oid],
    ) -> Option<Rc<TableDesc>> {
        if let Some(entry) = self.map.get(key)
            && entry.owner.upgrade().is_some_and(|arc| Arc::ptr_eq(&arc, shapes))
            && entry.io == *io
            && entry.search_path == search_path
        {
            #[cfg(test)]
            self.hits.set(self.hits.get() + 1);
            return Some(Rc::clone(&entry.desc));
        }
        #[cfg(test)]
        self.misses.set(self.misses.get() + 1);
        None
    }

    fn prune_dead(&mut self) {
        self.map.retain(|_, entry| entry.owner.strong_count() > 0);
        self.order.retain(|k| self.map.contains_key(k));
    }

    fn insert(
        &mut self,
        key: TableDescCacheKey,
        owner: Weak<RecordShapes>,
        io: IoConfig,
        search_path: Vec<Oid>,
        desc: Rc<TableDesc>,
    ) {
        let entry = TableDescCacheEntry { owner, io, search_path, desc };
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.map.entry(key) {
            e.insert(entry);
            return;
        }
        if self.map.len() >= TABLE_DESC_CACHE_MAX {
            self.prune_dead();
        }
        while self.map.len() >= TABLE_DESC_CACHE_MAX {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key);
        self.map.insert(key, entry);
    }
}

thread_local! {
    static TABLE_DESC_CACHE: RefCell<TableDescCache> = RefCell::new(TableDescCache::new());
}

pub(super) fn hash_value<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

pub(super) fn is_timestamp_sensitive_sql(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    const NEEDLES: &[&[u8]] = &[b"now", b"today", b"tomorrow", b"yesterday"];
    NEEDLES.iter().any(|needle| {
        bytes.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
    })
}

fn table_desc_cacheable(se: &SessionEnv, oid: Oid) -> bool {
    let snap = se.env.snapshot();
    let ver = snap.version();
    if ver.over != 0
        || ver.shared_over != 0
        || se.stored_env.is_some()
        || !se.env.renamed_labels().is_empty()
    {
        return false;
    }
    let Some(rel) = snap.relation(oid) else { return false };
    if rel.persistence == pgarbor_catalog::model::Persistence::Temp {
        return false;
    }
    if rel.columns.iter().any(|c| c.default.as_ref().is_some_and(|d| is_timestamp_sensitive_sql(&d.expr.sql))) {
        return false;
    }
    if snap.constraints_of(oid).iter().any(|c| c.check.as_ref().is_some_and(|e| is_timestamp_sensitive_sql(&e.sql))) {
        return false;
    }
    if snap.indexes_of(oid).iter().any(|i| {
        i.predicate.as_ref().is_some_and(|p| is_timestamp_sensitive_sql(&p.sql))
            || i.key_columns().iter().any(|k| k.expr.as_ref().is_some_and(|e| is_timestamp_sensitive_sql(&e.sql)))
    }) {
        return false;
    }
    true
}

fn table_desc_cache_key(se: &SessionEnv, shapes: &Arc<RecordShapes>, oid: Oid) -> TableDescCacheKey {
    TableDescCacheKey {
        scope_id: Arc::as_ptr(shapes) as usize,
        catalog_version: se.env.snapshot().version(),
        io_hash: hash_value(&se.io),
        database_oid: se.env.database(),
        search_path_hash: hash_value(se.env.search_path()),
        current_user: se.env.current_user(),
        temp_namespace: se.env.existing_temp_namespace(),
        rel_oid: oid,
    }
}

/// Cached description of table `oid` (module docs, "Building").
pub fn table_desc(cx: &ExecContext, oid: Oid) -> Result<Rc<TableDesc>> {
    let cached = cx.stmt.tables.borrow().get(&oid).cloned();
    if let Some(hit) = cached {
        return Ok(hit);
    }
    let cacheable = table_desc_cacheable(&cx.se, oid);
    if cacheable {
        let shapes = cx.se.env.shared_record_shapes();
        let key = table_desc_cache_key(&cx.se, &shapes, oid);
        if let Some(hit) = TABLE_DESC_CACHE.with(|c| {
            c.borrow().get(&key, &shapes, &cx.se.io, cx.se.env.search_path())
        }) {
            cx.stmt.tables.borrow_mut().insert(oid, Rc::clone(&hit));
            return Ok(hit);
        }
        let desc = Rc::new(build_table_desc(&cx.se, oid)?);
        TABLE_DESC_CACHE.with(|c| {
            c.borrow_mut().insert(
                key,
                Arc::downgrade(&shapes),
                cx.se.io.clone(),
                cx.se.env.search_path().to_vec(),
                Rc::clone(&desc),
            );
        });
        cx.stmt.tables.borrow_mut().insert(oid, Rc::clone(&desc));
        return Ok(desc);
    }
    let desc = Rc::new(build_table_desc(&cx.se, oid)?);
    cx.stmt.tables.borrow_mut().insert(oid, Rc::clone(&desc));
    Ok(desc)
}


#[path = "tabledesc_build.rs"]
mod build;
#[path = "tabledesc_expr.rs"]
mod expr;

pub use self::build::build_table_desc;
pub(crate) use self::build::{any_index, foreign_table_desc, leaf_partitions, move_referenced_side};
pub use self::expr::{bind_column_default_text, bind_stored_text, columns_to_input_refs};

#[cfg(test)]
#[path = "tabledesc_tests.rs"]
mod tests;
