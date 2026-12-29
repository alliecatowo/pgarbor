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
use crate::plfunc::{LANG_C, LANG_INTERNAL};
#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use pgarbor_catalog::index_am::{key_encoding_type, key_rule, support_proc, KeyRule, key_check, KeyCheck, returnable};
use pgarbor_catalog::model::{
    Column, Constraint, ConstraintKind, FkAction, FkMatch, GeneratedKind, IdentityKind, Index, IndexKey, IndexMethod,
    RelKind, StoredExpr,
};
use pgarbor_catalog::partition::all_partitions_of;
use pgarbor_catalog::persist::CatalogVersion;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::coerce::coerce_assignment;
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder, BoundArg, ExprCtx};
use pgarbor_sql::binder::stored::{bind_stored_expr, spell_out_row};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef};
use pgarbor_types::anon_record::RecordShapes;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::context::IoConfig;
use pgarbor_sql::source::SourceMap;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::varlena::Compression;
use pgarbor_types::physical::StoredColumn;
use pgarbor_types::{enum_type, Datum, TypeId};

use crate::context::{ExecContext, SessionEnv};
use crate::error::relation_vanished;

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
    fn of(env: &CatalogEnv) -> Option<Rc<RenamedLabels>> {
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

fn hash_value<T: Hash + ?Sized>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

fn is_timestamp_sensitive_sql(sql: &str) -> bool {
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

/// Same as [`table_desc`] but from a snapshot taken from `se.env` without a cache (used while the
/// `ExecContext` is mutably borrowed elsewhere, and by DDL follow-ups right after a catalog change).
pub fn build_table_desc(se: &SessionEnv, oid: Oid) -> Result<TableDesc> {
    describe(se, oid, false)
}

/// The row shape of a foreign table for a scan through its wrapper's handler.
pub(crate) fn foreign_table_desc(se: &SessionEnv, oid: Oid) -> Result<TableDesc> {
    describe(se, oid, true)
}

fn describe(se: &SessionEnv, oid: Oid, foreign: bool) -> Result<TableDesc> {
    let snap = se.env.snapshot();
    let rel = snap.relation(oid).ok_or_else(|| relation_vanished(oid))?;
    // Row storage is what DML and table-shaped DDL need; views, indexes, sequences, ... have none.
    // A partitioned table has no rows of its own: DML routes them to partitions (`crate::partition`),
    // so its (partitioned) indexes and outgoing foreign keys are maintained on the partitions.
    // A view has no rows either, but a write takes its row shape: for its triggers, and for a MERGE whose
    // actions all do nothing.
    let view = rel.kind == RelKind::View;
    if rel.kind == RelKind::ForeignTable && !foreign {
        return Err(pgarbor_catalog::ddl::foreign::no_access(snap, oid));
    }
    if !view && !foreign && !matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
        return Err(relation_vanished(oid));
    }
    let partitioned = rel.kind == RelKind::PartitionedTable;
    let schema = namespace_name(snap, rel.namespace)?;
    let cols = rel.columns.iter().map(|c| col_desc(se, c)).collect::<Result<Vec<ColDesc>>>()?;
    let indexes = if partitioned { Vec::new() } else { index_descs(se, snap, oid, true)? };
    let unfinished = if partitioned { Vec::new() } else { index_descs(se, snap, oid, false)? };
    let checks = check_descs(se, snap, oid)?;
    let mut virtual_not_null: Vec<(usize, BoundExpr)> = Vec::new();
    for (slot, c) in rel.columns.iter().enumerate() {
        if c.dropped || !c.not_null || c.generated != Some(GeneratedKind::Virtual) {
            continue;
        }
        if let Some(d) = c.default.as_ref() {
            let g = bind_column_default_text(se, &d.expr, oid, &c.name, c.type_id)?;
            virtual_not_null.push((slot, columns_to_input_refs(expand_virtual_columns(se, snap, oid, g)?)?));
        }
    }
    let mut stored_generated = Vec::new();
    for c in &rel.columns {
        if c.dropped || c.generated != Some(GeneratedKind::Stored) {
            continue;
        }
        if let Some(d) = c.default.as_ref() {
            let g = bind_column_default_text(se, &d.expr, oid, &c.name, c.type_id)?;
            let g = expand_virtual_columns(se, snap, oid, g)?;
            let g = g.transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
                if matches!(&node.kind, ExprKind::Column(c)
                    if c.levels_up == 0 && c.rt_index == 1 && c.attnum == -6)
                {
                    return Ok(BoundExpr::new(ExprKind::Const(Datum::Oid(oid)), node.ty));
                }
                Ok(node)
            })?;
            stored_generated.push((c.attnum, columns_to_input_refs(g)?));
        }
    }
    let fks_out = if partitioned { Vec::new() } else { outgoing_fks(snap, oid)? };
    let fks_in = incoming_fks(snap, oid)?;
    Ok(TableDesc {
        oid,
        schema,
        name: rel.name.clone(),
        kind: rel.kind,
        cols,
        indexes,
        unfinished,
        checks,
        virtual_not_null,
        stored_generated,
        fks_out,
        fks_in,
        renamed_labels: RenamedLabels::of(&se.env),
        toast_target: rel.options.iter().find_map(|o| o.strip_prefix("toast_tuple_target=")?.parse().ok()),
        fill_reserve: pgarbor_common::page::reserve_of(
            rel.options.iter().find_map(|o| o.strip_prefix("fillfactor=")?.parse().ok()).unwrap_or(100),
        ),
    })
}

/// The foreign keys rows of `oid` must satisfy: its own and, for a partition, those declared on
/// the partitioned tables above it (same constraint name, columns matched by name).
fn outgoing_fks(snap: &CatalogSnapshot, oid: Oid) -> Result<Vec<FkDesc>> {
    let mut out = Vec::new();
    let mut tables = vec![oid];
    tables.extend(snap.partition_ancestors(oid));
    for table in tables {
        for c in snap.constraints_of(table) {
            // A derived key is enforced through the constraint it comes from.
            if c.kind != ConstraintKind::ForeignKey || !c.enforced || c.parent != 0 {
                continue;
            }
            let mut fk = fk_desc(snap, c)?;
            if table != oid {
                move_referencing_side(snap, &mut fk, table, oid)?;
                (fk.fk_schema, fk.fk_table_name) = qualified_rel_name(snap, oid)?;
            }
            out.push(fk);
        }
    }
    Ok(out)
}

/// The foreign keys that reference rows of `oid`, directly or through a partitioned table above
/// it. A key declared on a partitioned referencing table yields one entry per leaf partition (where
/// the rows are), keeping the partitioned table's name for messages. A partition of a referenced
/// table is reported as PostgreSQL's per-partition clone, `<constraint>_<n>`.
fn incoming_fks(snap: &CatalogSnapshot, oid: Oid) -> Result<Vec<FkDesc>> {
    let mut out = Vec::new();
    let mut tables = vec![oid];
    tables.extend(snap.partition_ancestors(oid));
    for table in tables {
        for c in snap.foreign_keys_referencing(table) {
            if c.kind != ConstraintKind::ForeignKey || !c.enforced || c.parent != 0 {
                continue;
            }
            let mut fk = fk_desc(snap, c)?;
            if table != oid {
                if let Some(row) = snap.referenced_side_row(c.oid, oid) {
                    fk.name = row.name.clone();
                }
                move_referenced_side(snap, &mut fk, oid)?;
            }
            let leaves = if snap.relation(c.table).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
                leaf_partitions(snap, c.table)?
            } else {
                Vec::new()
            };
            // With no partition to store rows, the declared entry still runs the action's statement.
            if leaves.is_empty() {
                out.push(fk);
                continue;
            }
            for leaf in leaves {
                let mut per_leaf = fk.clone();
                move_referencing_side(snap, &mut per_leaf, c.table, leaf)?;
                out.push(per_leaf);
            }
        }
    }
    Ok(out)
}

/// All partitions below `table`, at any depth, also those that are being detached.
fn partition_descendants(snap: &CatalogSnapshot, table: Oid) -> Result<Vec<Oid>> {
    let mut out: Vec<Oid> = all_partitions_of(snap, table)?.into_iter().map(|(c, _)| c).collect();
    let mut next = 0;
    while let Some(&child) = out.get(next) {
        next += 1;
        for (grandchild, _) in all_partitions_of(snap, child)? {
            if !out.contains(&grandchild) {
                out.push(grandchild);
            }
        }
    }
    Ok(out)
}

/// The partitions below `table` that store rows, as foreign keys see them. Their queries always use a new
/// snapshot (PG `ri_PerformCheck`), so a partition that is being detached is no longer one.
pub(crate) fn leaf_partitions(snap: &CatalogSnapshot, table: Oid) -> Result<Vec<Oid>> {
    let mut all = partition_descendants(snap, table)?;
    let leaving = |oid: Oid| oid != table && snap.relation(oid).is_some_and(|r| r.detach_pending);
    all.retain(|t| snap.relation(*t).is_some_and(|r| r.kind != RelKind::PartitionedTable));
    all.retain(|t| {
        let mut line = std::iter::once(*t).chain(snap.partition_ancestors(*t)).take_while(|oid| *oid != table);
        !line.any(leaving)
    });
    Ok(all)
}

/// Attribute numbers of relation `from` translated to the same-named columns of `to`.
fn remap_attnums(snap: &CatalogSnapshot, from: Oid, to: Oid, attnums: &[i16]) -> Result<Vec<i16>> {
    let from_rel = snap.relation(from).ok_or_else(|| relation_vanished(from))?;
    let to_rel = snap.relation(to).ok_or_else(|| relation_vanished(to))?;
    attnums
        .iter()
        .map(|&a| {
            from_rel
                .column(a)
                .and_then(|c| to_rel.column_by_name(&c.name))
                .map(|c| c.attnum)
                .ok_or_else(|| PgError::internal(format!("attribute {a} of relation {from} has no counterpart in {to}")))
        })
        .collect()
}

/// Re-express the referencing columns of `fk`, declared on `from`, on its partition `to`.
fn move_referencing_side(snap: &CatalogSnapshot, fk: &mut FkDesc, from: Oid, to: Oid) -> Result<()> {
    fk.cols = remap_attnums(snap, from, to, &fk.cols)?;
    fk.delete_set_columns = remap_attnums(snap, from, to, &fk.delete_set_columns)?;
    fk.fk_table = to;
    Ok(())
}

/// Re-express the referenced side of `fk` on partition `to` of the referenced table: its columns
/// and its partition of the referenced unique index.
pub(crate) fn move_referenced_side(snap: &CatalogSnapshot, fk: &mut FkDesc, to: Oid) -> Result<()> {
    let belongs = |mut index: Oid| {
        // The chain is at most as deep as the partition tree.
        for _ in 0..=snap.partition_ancestors(to).len() {
            if index == fk.ref_index {
                return true;
            }
            match snap.index(index) {
                Some(i) => index = i.parent,
                None => break,
            }
        }
        false
    };
    let index = snap
        .indexes_of(to)
        .into_iter()
        .find(|i| belongs(i.oid))
        .map(|i| i.oid)
        .ok_or_else(|| PgError::internal(format!("partition {to} has no partition of index {}", fk.ref_index)))?;
    fk.ref_cols = remap_attnums(snap, fk.ref_table, to, &fk.ref_cols)?;
    fk.ref_index = index;
    fk.ref_table = to;
    (fk.ref_schema, fk.ref_table_name) = qualified_rel_name(snap, to)?;
    Ok(())
}

/// Schema name of a namespace OID (a missing namespace is catalog corruption: XX000).
fn namespace_name(snap: &CatalogSnapshot, oid: Oid) -> Result<String> {
    snap.namespace(oid)
        .map(|n| n.name.clone())
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for namespace {oid}")))
}

/// (schema, relation name) of a relation OID.
fn qualified_rel_name(snap: &CatalogSnapshot, oid: Oid) -> Result<(String, String)> {
    let rel = snap.relation(oid).ok_or_else(|| relation_vanished(oid))?;
    Ok((namespace_name(snap, rel.namespace)?, rel.name.clone()))
}

/// One attribute slot. `missing` is parsed from the stored text with the column type's input function.
fn col_desc(se: &SessionEnv, c: &Column) -> Result<ColDesc> {
    let missing = match (&c.missing_value, c.dropped) {
        (Some(text), false) => Some(pgarbor_types::io::input(&se.io_ctx(), c.type_id, text)?),
        _ => None,
    };
    Ok(ColDesc {
        attnum: c.attnum,
        name: c.name.clone(),
        ty: c.type_id,
        not_null: c.not_null,
        dropped: c.dropped,
        generated: c.generated,
        identity: c.identity.map(|i| i.kind),
        missing,
        storage: c.storage,
        compression: c.compression.and_then(Compression::from_char),
        collation: c.collation,
    })
}

/// The indexes of `table` that are kept up to date and are, or are not, `valid`: primary key first, then other unique, then the rest; ties by OID
/// (`constraints_of`/`indexes_of` are OID-sorted, and the sort below is stable).
fn index_descs(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid, valid: bool) -> Result<Vec<IndexDesc>> {
    let mut indexes: Vec<&Index> = snap
        .indexes_of(table)
        .into_iter()
        .filter(|i| i.is_ready() && i.valid == valid)
        .collect();
    indexes.sort_by_key(|i| (index_group(i), i.oid));
    indexes.into_iter().map(|i| index_desc(se, snap, table, i)).collect()
}

/// The descriptor of an index in whatever state, for its build.
pub(crate) fn any_index(se: &SessionEnv, index: Oid) -> Result<IndexDesc> {
    let snap = se.env.snapshot();
    let i = snap.index(index).ok_or_else(|| crate::error::relation_vanished(index))?;
    index_desc(se, snap, i.table, i)
}

fn index_group(i: &Index) -> u8 {
    if i.primary {
        0
    } else if i.unique {
        1
    } else {
        2
    }
}

fn index_desc(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid, i: &Index) -> Result<IndexDesc> {
    let mut keys = Vec::with_capacity(i.key_columns().len());
    let mut key_cols = Vec::with_capacity(i.key_columns().len());
    let mut rules = Vec::with_capacity(i.key_columns().len());
    let mut support = Vec::with_capacity(i.key_columns().len());
    let mut checks = Vec::with_capacity(i.key_columns().len());
    for k in i.key_columns() {
        // CREATE INDEX accepts only operator classes that have a rule.
        let rule = key_rule(&se.env, k.opclass).ok_or_else(|| {
            PgError::internal(format!("index \"{}\" has unsupported operator class {}", i.name, k.opclass))
        })?;
        rules.push(rule);
        support.push(match rule {
            KeyRule::Compared | KeyRule::HashBy => Some(support_function(se, k.opclass, k.entry_collation, &i.name)?),
            _ => None,
        });
        checks.push(key_check(&se.env, k.opclass));
        keys.push(index_key_desc(se, table, k)?);
        key_cols.push(KeyColumn {
            ty: key_encoding_type(&se.env, k.type_id, k.opclass),
            desc: k.descending,
            nulls_first: k.nulls_first,
            collation: k.entry_collation,
        });
    }
    let mut include = Vec::with_capacity(i.include_columns().len());
    for k in i.include_columns() {
        include.push(index_key_desc(se, table, k)?);
    }
    let returned = match i.method {
        IndexMethod::Gist | IndexMethod::SpGist => {
            let classes = i.key_columns().iter().enumerate();
            classes.map(|(n, k)| returnable(&se.env, i.method, n + 1, Some(k.opclass)) == Some(true)).collect()
        }
        _ => Vec::new(),
    };
    let predicate = i.predicate.as_ref().map(|p| bound_row_expr(se, p, table)).transpose()?;
    let constraint = i.constraint.and_then(|co| snap.constraint(co).map(|c| (co, c.name.clone())));
    let mut exclusion = Vec::new();
    let ops = i.constraint.and_then(|co| snap.constraint(co)).map(|c| c.exclusion_ops.as_slice()).unwrap_or_default();
    for (oid, key) in ops.iter().zip(i.key_columns()) {
        let op = se.env.operator_info(*oid).ok_or_else(|| PgError::internal(format!("cache lookup failed for operator {oid}")))?;
        exclusion.push(OpRef {
            op: op.oid,
            proc: op.proc,
            name: op.name,
            volatility: Volatility::Immutable,
            strict: true,
            collation: key.entry_collation,
        });
    }
    Ok(IndexDesc {
        checks,
        stale: i.stale_keys(&se.env),
        exclusion,
        oid: i.oid,
        name: i.name.clone(),
        valid: i.valid,
        unique: i.unique && !i.exclusion,
        without_overlaps: i.unique && i.exclusion,
        primary: i.primary,
        deferrable: !i.immediate,
        nulls_not_distinct: i.nulls_not_distinct,
        keys,
        include,
        key_cols,
        predicate,
        constraint,
        method: i.method,
        rules,
        key_options: match i.key_columns().iter().all(|k| k.opclass_options.is_empty()) {
            true => Vec::new(),
            false => i.key_columns().iter().map(|k| k.option_texts()).collect(),
        },
        support,
        returned,
        options: i.options.clone(),
    })
}

/// Support function 1 of a user or extension operator class. Like PostgreSQL, index code calls it with the collation
/// of the key (`indcollation`; 0 for those in code point order) and without looking at EXECUTE.
fn support_function(se: &SessionEnv, opclass: Oid, collation: Oid, index: &str) -> Result<OpRef> {
    let proc = support_proc(&se.env, opclass, 1)
        .ok_or_else(|| PgError::internal(format!("missing support function 1 for index \"{index}\"")))?;
    // The body of a user-defined routine does not learn the collation of its call. The functions of an
    // extension (C) are built in and do.
    let has_body = || se.env.snapshot().function(proc).is_none_or(|f| ![LANG_INTERNAL, LANG_C].contains(&f.language));
    if collation != 0 && proc >= crate::eval_call::FIRST_USER_OID && has_body() {
        return Err(PgError::unimplemented("SQL-14", "user-defined functions and operators with ICU collations"));
    }
    Ok(OpRef { op: 0, proc, name: format!("support function {proc}"), volatility: Volatility::Immutable, strict: false, collation })
}

fn index_key_desc(se: &SessionEnv, table: Oid, k: &IndexKey) -> Result<IdxKeyDesc> {
    let (expr, label) = match &k.expr {
        Some(stored) => {
            // Errors name the functions of a key as the current search path needs them (PG `pg_get_indexdef_columns`).
            // The detail prints the key in pretty mode (PG `pg_get_indexdef_columns(oid, true)`): `c2::circle`, not `(c2)::circle`.
            let pretty = pgarbor_catalog::printer::PrintStyle::new(true);
            let owner = pgarbor_catalog::printer::TextOwner::Relation(table);
            let shown = se.env.print_stored(owner, stored, pretty).unwrap_or(std::borrow::Cow::Borrowed(&stored.sql));
            (Some(bound_row_expr(se, stored, table)?), pgarbor_catalog::deparse::index_expr_detail_text(&shown))
        }
        None => (None, pgarbor_types::text::format::quote_identifier(&k.name)?),
    };
    Ok(IdxKeyDesc { column: k.column, expr, ty: k.type_id, descending: k.descending, nulls_first: k.nulls_first, label })
}

/// Enforced CHECK constraints of `table`, bound over the full row (`NOT NULL` is a column flag).
fn check_descs(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid) -> Result<Vec<CheckDesc>> {
    let mut out = Vec::new();
    for c in snap.constraints_of(table) {
        if c.kind != ConstraintKind::Check || !c.enforced {
            continue;
        }
        let stored = c
            .check
            .as_ref()
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for constraint {}", c.oid)))?;
        // VIRTUAL generated columns are NULL in storage: a CHECK reads their generation expression
        // (PG `expand_generated_columns_in_expr` in `ExecRelCheck`).
        let bound = expand_virtual_columns(se, snap, table, bind_stored_text(se, stored, table)?)?;
        out.push(CheckDesc {
            oid: c.oid,
            name: c.name.clone(),
            expr: columns_to_input_refs(bound)?,
            validated: c.validated,
        });
    }
    Ok(out)
}

/// Replace references to VIRTUAL generated columns of `table` (bind-time `Column{rt_index: 1}`) with
/// their bound generation expressions, which themselves reference only non-virtual columns.
fn expand_virtual_columns(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid, expr: BoundExpr) -> Result<BoundExpr> {
    let rel = match snap.relation(table) {
        Some(r) => r,
        None => return Ok(expr),
    };
    let mut gens: Vec<(i16, BoundExpr)> = Vec::new();
    for c in rel.columns.iter() {
        if c.dropped || c.generated != Some(GeneratedKind::Virtual) {
            continue;
        }
        if let Some(d) = c.default.as_ref() {
            let mut g = bind_column_default_text(se, &d.expr, table, &c.name, c.type_id)?;
            // The column's collation, not that of its expression (PG `expand_generated_columns_in_expr`).
            if c.collation != 0 && g.collation != c.collation {
                let kind = ExprKind::Collate(Box::new(pgarbor_sql::ir::CollateExpr { arg: g, collation: c.collation }));
                g = BoundExpr::new(kind, c.type_id).collated(c.collation);
            }
            gens.push((c.attnum, g));
        }
    }
    if gens.is_empty() {
        return Ok(expr);
    }
    expr.transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &node.kind
            && c.levels_up == 0 && c.rt_index == 1
                && let Some((_, g)) = gens.iter().find(|(a, _)| *a == c.attnum) {
                    return Ok(g.clone());
                }
        Ok(node)
    })
}

fn fk_desc(snap: &CatalogSnapshot, c: &Constraint) -> Result<FkDesc> {
    let fk = c
        .fk
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for constraint {}", c.oid)))?;
    let (fk_schema, fk_table_name) = qualified_rel_name(snap, c.table)?;
    let (ref_schema, ref_table_name) = qualified_rel_name(snap, fk.ref_table)?;
    Ok(FkDesc {
        oid: c.oid,
        name: c.name.clone(),
        fk_table: c.table,
        fk_schema,
        fk_table_name,
        cols: c.columns.clone(),
        ref_table: fk.ref_table,
        ref_schema,
        ref_table_name,
        ref_cols: fk.ref_columns.clone(),
        ref_index: fk.ref_index,
        on_update: fk.on_update,
        on_delete: fk.on_delete,
        match_type: fk.match_type,
        deferrable: c.deferrable,
        initially_deferred: c.initially_deferred,
        validated: c.validated,
        delete_set_columns: fk.delete_set_columns.clone(),
        period: c.period,
    })
}

/// Bind stored text and rewrite its column references to table-row inputs.
fn bound_row_expr(se: &SessionEnv, stored: &StoredExpr, rel_oid: Oid) -> Result<BoundExpr> {
    columns_to_input_refs(bind_stored_text(se, stored, rel_oid)?)
}

/// Parse and bind a catalog expression (`StoredExpr::sql`) in the scope of relation `rel_oid`:
/// creates a `BindContext` from `se` (env, `BindSession{database: se.services.database_name()}`,
/// `se.io`, `se.statement_ts`, no declared params) and a throwaway `Binder`
/// (`pgarbor_sql::binder::stored::bind_stored_expr`, `ExprCtx::check()`/`column_default()` as
/// appropriate). Columns bind to `Column{levels_up:0, rt_index:1, attnum}`; apply
/// [`columns_to_input_refs`] to make the result executable over a table row. Class 42 bind errors
/// are reported as they are; any other failure is XX000 `could not bind stored expression`.
pub fn bind_stored_text(se: &SessionEnv, stored: &StoredExpr, rel_oid: Oid) -> Result<BoundExpr> {
    bind_stored_text_as(se, stored, rel_oid, None)
}

/// Like [`bind_stored_text`] for a column DEFAULT: the bound text is assignment-coerced to the
/// column type (PG `build_column_default` / `cookDefault` store the cast; the deparsed text drops
/// the implicit cast, so `nextval()` (bigint) for an int4 column must be recast here or the value
/// has the wrong datum variant).
pub fn bind_column_default_text(
    se: &SessionEnv,
    stored: &StoredExpr,
    rel_oid: Oid,
    col_name: &str,
    col_type: TypeId,
) -> Result<BoundExpr> {
    bind_stored_text_as(se, stored, rel_oid, Some((col_name, col_type)))
}

const BOUND_EXPR_CACHE_MAX: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BoundExprCacheKey {
    database_oid: Oid,
    env_scope: usize,
    catalog_version: CatalogVersion,
    rel_oid: Oid,
    sql_hash: u64,
    sql_len: usize,
    expr_ctx_tag: u8,
    target_type: Option<TypeId>,
    io_hash: u64,
    search_path_hash: u64,
    current_user: Oid,
    temp_namespace: Option<Oid>,
}

struct BoundExprCacheEntry {
    owner: Weak<RecordShapes>,
    io: IoConfig,
    search_path: Vec<Oid>,
    sql: String,
    depends_on: Vec<pgarbor_catalog::model::ObjectAddress>,
    casts: Vec<pgarbor_catalog::model::StoredCast>,
    xml_names: Vec<Vec<String>>,
    shapes: Vec<pgarbor_catalog::model::RelShape>,
    generated_aliases: Vec<String>,
    expr: Arc<BoundExpr>,
}

struct BoundExprCache {
    map: HashMap<BoundExprCacheKey, BoundExprCacheEntry>,
    order: VecDeque<BoundExprCacheKey>,
    #[cfg(test)]
    hits: Cell<u64>,
    #[cfg(test)]
    misses: Cell<u64>,
}

impl BoundExprCache {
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
        key: &BoundExprCacheKey,
        owner: &Arc<RecordShapes>,
        io: &IoConfig,
        search_path: &[Oid],
        stored: &StoredExpr,
    ) -> Option<Arc<BoundExpr>> {
        if let Some(entry) = self.map.get(key)
            && entry.owner.upgrade().is_some_and(|arc| Arc::ptr_eq(&arc, owner))
            && entry.io == *io
            && entry.search_path == search_path
            && entry.sql == stored.sql
            && entry.depends_on == stored.depends_on
            && entry.casts == stored.casts
            && entry.xml_names == stored.xml_names
            && entry.shapes == stored.shapes
            && entry.generated_aliases == stored.generated_aliases
        {
            #[cfg(test)]
            self.hits.set(self.hits.get() + 1);
            return Some(Arc::clone(&entry.expr));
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
        key: BoundExprCacheKey,
        owner: Weak<RecordShapes>,
        io: IoConfig,
        search_path: Vec<Oid>,
        stored: &StoredExpr,
        expr: Arc<BoundExpr>,
    ) {
        let entry = BoundExprCacheEntry {
            owner,
            io,
            search_path,
            sql: stored.sql.clone(),
            depends_on: stored.depends_on.clone(),
            casts: stored.casts.clone(),
            xml_names: stored.xml_names.clone(),
            shapes: stored.shapes.clone(),
            generated_aliases: stored.generated_aliases.clone(),
            expr,
        };
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.map.entry(key) {
            e.insert(entry);
            return;
        }
        if self.map.len() >= BOUND_EXPR_CACHE_MAX {
            self.prune_dead();
        }
        while self.map.len() >= BOUND_EXPR_CACHE_MAX {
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
    static BOUND_EXPR_CACHE: RefCell<BoundExprCache> = RefCell::new(BoundExprCache::new());
    static STORED_TEXT_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct StoredTextGuard;

impl StoredTextGuard {
    fn enter() -> Self {
        STORED_TEXT_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
        Self
    }
}

impl Drop for StoredTextGuard {
    fn drop(&mut self) {
        STORED_TEXT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

fn bound_expr_cache_key(
    se: &SessionEnv,
    shapes: &Arc<RecordShapes>,
    stored: &StoredExpr,
    rel_oid: Oid,
    target_type: Option<TypeId>,
) -> BoundExprCacheKey {
    BoundExprCacheKey {
        database_oid: se.env.database(),
        env_scope: Arc::as_ptr(shapes) as usize,
        catalog_version: se.env.snapshot().version(),
        rel_oid,
        sql_hash: hash_value(stored.sql.as_str()),
        sql_len: stored.sql.len(),
        expr_ctx_tag: u8::from(target_type.is_some()),
        target_type,
        io_hash: hash_value(&se.io),
        search_path_hash: hash_value(se.env.search_path()),
        current_user: se.env.current_user(),
        temp_namespace: se.env.existing_temp_namespace(),
    }
}

fn bind_stored_text_as(
    se: &SessionEnv,
    stored: &StoredExpr,
    rel_oid: Oid,
    target: Option<(&str, TypeId)>,
) -> Result<BoundExpr> {
    let nested = STORED_TEXT_DEPTH.with(|d| d.get() > 0);
    let _guard = StoredTextGuard::enter();
    let ver = se.env.snapshot().version();
    let cacheable = !nested
        && ver.over == 0
        && ver.shared_over == 0
        && se.stored_env.is_none()
        && se.env.renamed_labels().is_empty()
        && !is_timestamp_sensitive_sql(&stored.sql);
    let cache_bundle = if cacheable {
        let shapes = se.env.shared_record_shapes();
        let key = bound_expr_cache_key(se, &shapes, stored, rel_oid, target.map(|(_, ty)| ty));
        if let Some(hit) = BOUND_EXPR_CACHE.with(|c| {
            c.borrow().get(&key, &shapes, &se.io, se.env.search_path(), stored)
        }) {
            return Ok((*hit).clone());
        }
        Some((shapes, key))
    } else {
        None
    };
    let env = se.stored_text_env();
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: se.services.database_name() },
        io_config: se.io.clone(),
        statement_timestamp: se.txn_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(&stored.sql);
    let mut binder = Binder::new(&ctx, &src);
    let bound = match bind_stored_expr(&mut binder, stored, rel_oid, ExprCtx::check()) {
        Ok(expr) => expr,
        // Unimplemented features of a stored expression keep their 0A000 so they are not masked.
        Err(e) if e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED => return Err(e),
        // An expression that no longer type-checks after `ALTER COLUMN TYPE` reports what parsing
        // it anew reports (class 42), as PG does when it rebuilds constraints and indexes. The
        // position would point into the stored text, so it is dropped.
        Err(mut e) if e.sqlstate.class() == "42" => {
            e.position = None;
            return Err(e);
        }
        Err(_) => return Err(PgError::internal("could not bind stored expression")),
    };
    let bound = match env.snapshot().relation(rel_oid) {
        Some(rel) => spell_out_row(bound, rel_oid, rel.columns.iter().map(|c| (c.name.as_str(), c.type_id, c.dropped)))?,
        None => bound,
    };
    let result = match target {
        None => bound,
        // The text leaves the implicit cast to the column type out; the casts recorded with it do not.
        Some((name, ty)) => {
            let _casts = env.enter_stored_casts(stored);
            coerce_assignment(&mut binder, &BoundArg::new(bound, None), name, ty)?
        }
    };
    if let Some((shapes, key)) = cache_bundle {
        BOUND_EXPR_CACHE.with(|c| {
            c.borrow_mut().insert(
                key,
                Arc::downgrade(&shapes),
                se.io.clone(),
                se.env.search_path().to_vec(),
                stored,
                Arc::new(result.clone()),
            );
        });
    }
    Ok(result)
}

/// Rewrite bind-time `Column{levels_up: 0, rt_index: 1, attnum}` into `InputRef(attnum - 1)` (uses
/// `BoundExpr::transform` from `pgarbor_sql::ir::expr_walk`). Other column references (outer
/// levels, rt_index != 1, whole-row, system columns) are an error XX000 (they cannot occur in
/// stored table expressions). Sub-links are not allowed in stored expressions either.
pub fn columns_to_input_refs(expr: BoundExpr) -> Result<BoundExpr> {
    expr.transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
        let BoundExpr { kind, ty, collation } = node;
        match kind {
            ExprKind::Column(c) => {
                if c.levels_up == 0 && c.rt_index == 1 && c.attnum >= 1 {
                    Ok(BoundExpr::input_ref((c.attnum - 1) as u32, ty))
                } else {
                    Err(PgError::internal("could not bind stored expression: unexpected column reference"))
                }
            }
            ExprKind::OuterRef(_) | ExprKind::SubLink(_) | ExprKind::SubPlan(_) => {
                Err(PgError::internal("could not bind stored expression: unexpected sub-query or outer reference"))
            }
            other => Ok(BoundExpr { kind: other, ty, collation }),
        }
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
    use pgarbor_catalog::model::{DropBehavior, Persistence};
    use pgarbor_catalog::{testing, CatalogEnv};
    use pgarbor_common::MemKv;
    use pgarbor_types::context::IoConfig;

    use super::*;
    use crate::context::{NoGuc, NoServices};
    use crate::memtxn::MemTxn;

    /// CREATE TABLE `name` in the creation schema of `env`; returns its OID and the next env.
    fn make_table(
        kv: &mut MemKv,
        env: &CatalogEnv,
        name: &str,
        columns: Vec<ColumnSpec>,
        constraints: Vec<ConstraintSpec>,
    ) -> Result<(Oid, CatalogEnv)> {
        let spec = CreateTableSpec {
            namespace: env.creation_namespace()?,
            name: name.to_string(),
            owner: env.current_user(),
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns,
            constraints,
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut oid = 0;
        let (_, next) = testing::run(kv, env, |t| {
            oid = t.create_table(&spec)?.map(|c| c.table).unwrap_or(0);
            Ok(())
        })?;
        Ok((oid, next))
    }

    fn session<'a>(env: CatalogEnv, guc: &'a NoGuc, services: &'a NoServices, rng: &'a Cell<u128>) -> SessionEnv<'a> {
        SessionEnv::new(env, IoConfig::default(), guc, services, rng, 0, 0)
    }

    fn pk(columns: &[&str]) -> ConstraintSpec {
        ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
            columns: columns.iter().map(|s| s.to_string()).collect(),
            include: Vec::new(),
        })
    }

    #[test]
    fn describes_keys_and_foreign_keys() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (parent, env) = make_table(&mut kv, &env, "p", vec![ColumnSpec::new("id", TypeId::INT4)], vec![pk(&["id"])])?;
        let fk = ConstraintSpec::new(ConstraintSpecKind::ForeignKey {
            columns: vec!["pid".into()],
            ref_table: parent,
            ref_columns: Vec::new(),
            on_update: FkAction::NoAction,
            on_delete: FkAction::NoAction,
            match_type: FkMatch::Simple,
            delete_set_columns: Vec::new(),
        });
        let (child, env) = make_table(
            &mut kv,
            &env,
            "c",
            vec![
                ColumnSpec::new("a", TypeId::INT4),
                ColumnSpec::new("b", TypeId::TEXT),
                ColumnSpec::new("pid", TypeId::INT4),
            ],
            vec![pk(&["a"]), fk],
        )?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = session(env, &guc, &services, &rng);

        let td = build_table_desc(&se, child)?;
        assert_eq!(td.schema, "public");
        assert_eq!(td.name, "c");
        assert_eq!(td.ncols(), 3);
        assert_eq!(td.indexes.len(), 1);
        let pk_idx = td.primary_index().expect("primary key index");
        assert!(pk_idx.primary && pk_idx.unique);
        assert_eq!(pk_idx.keys[0].column, Some(1));
        assert_eq!(pk_idx.key_cols.len(), 1);
        assert!(pk_idx.constraint.is_some());
        assert_eq!(td.fks_out.len(), 1);
        let fk_out = &td.fks_out[0];
        assert_eq!((fk_out.fk_table_name.as_str(), fk_out.ref_table_name.as_str()), ("c", "p"));
        assert_eq!(fk_out.cols, vec![3]);
        assert_eq!(fk_out.ref_cols, vec![1]);
        assert_eq!(fk_out.ref_table, parent);
        assert!(td.fks_in.is_empty());

        let pd = build_table_desc(&se, parent)?;
        assert_eq!(pd.fks_in.len(), 1);
        assert_eq!(pd.fks_in[0].name, fk_out.name);
        assert_eq!(pd.fks_in[0].fk_table_name, "c");
        assert!(pd.fks_out.is_empty());
        assert!(pd.checks.is_empty());
        Ok(())
    }

    #[test]
    fn primary_index_is_listed_before_other_unique_indexes() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let unique = ConstraintSpec::new(ConstraintSpecKind::Unique {
            columns: vec!["b".into()],
            include: Vec::new(),
            nulls_not_distinct: false,
        });
        let (t, env) = make_table(
            &mut kv,
            &env,
            "t",
            vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
            vec![unique, pk(&["a"])],
        )?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = session(env, &guc, &services, &rng);
        let td = build_table_desc(&se, t)?;
        assert_eq!(td.indexes.len(), 2);
        assert!(td.indexes[0].primary);
        assert!(td.indexes[1].unique && !td.indexes[1].primary);
        assert_eq!(td.indexes[1].keys[0].column, Some(2));
        Ok(())
    }

    #[test]
    fn missing_values_and_dropped_slots() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = make_table(
            &mut kv,
            &env,
            "t",
            vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("gone", TypeId::TEXT)],
            Vec::new(),
        )?;
        let mut added = ColumnSpec::new("b", TypeId::INT4);
        added.default = Some(StoredExpr::new("5"));
        added.fast_default = Some("5".into());
        let (_, env) = testing::run(&mut kv, &env, |x| x.add_column(t, &added, false).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |x| x.drop_column(t, "gone", DropBehavior::Restrict, false).map(|_| ()))?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = session(env, &guc, &services, &rng);

        let td = build_table_desc(&se, t)?;
        assert_eq!(td.ncols(), 3);
        assert!(td.cols[1].dropped);
        assert!(td.cols[0].missing.is_none());
        assert_eq!(td.cols[2].missing, Some(Datum::Int4(5)));
        // A stored row written before ADD COLUMN has one value: the dropped slot is NULL, `b` = 5.
        assert_eq!(td.complete_row(vec![Datum::Int4(1)]), vec![Datum::Int4(1), Datum::Null, Datum::Int4(5)]);
        assert_eq!(td.complete_row(vec![Datum::Int4(1), Datum::Text("x".into()), Datum::Int4(9), Datum::Null]).len(), 3);
        Ok(())
    }

    #[test]
    fn table_desc_is_cached_per_statement() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = make_table(&mut kv, &env, "t", vec![ColumnSpec::new("a", TypeId::INT4)], Vec::new())?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = session(env, &guc, &services, &rng);
        let mut txn = MemTxn::new();
        let cx = ExecContext::new(&mut txn, se);
        let first = table_desc(&cx, t)?;
        let second = table_desc(&cx, t)?;
        assert!(Rc::ptr_eq(&first, &second));
        assert_eq!(first.name, "t");
        assert!(table_desc(&cx, t + 100_000).is_err());
        Ok(())
    }

    #[test]
    fn columns_become_input_refs() -> Result<()> {
        let e = columns_to_input_refs(BoundExpr::column(0, 1, 2, TypeId::INT4))?;
        assert!(matches!(e.kind, ExprKind::InputRef(1)));
        assert!(columns_to_input_refs(BoundExpr::column(1, 1, 1, TypeId::INT4)).is_err());
        assert!(columns_to_input_refs(BoundExpr::column(0, 2, 1, TypeId::INT4)).is_err());
        assert!(columns_to_input_refs(BoundExpr::column(0, 1, 0, TypeId::INT4)).is_err());
        Ok(())
    }

    // Needs SQL-29 (stored expression binding). Evaluating the CHECK over a row is left to EXE-31 tests.
    #[test]
    fn check_constraint_binds_over_row() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let check = ConstraintSpec::new(ConstraintSpecKind::Check {
            expr: StoredExpr::new("(a > 0)"),
            columns: vec!["a".into()],
            no_inherit: false,
        });
        let (t, env) = make_table(
            &mut kv,
            &env,
            "t",
            vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
            vec![pk(&["a"]), check],
        )?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se = session(env, &guc, &services, &rng);
        let td = build_table_desc(&se, t)?;
        assert_eq!(td.ncols(), 2);
        assert_eq!(td.primary_index().and_then(|i| i.keys[0].column), Some(1));
        assert_eq!(td.checks.len(), 1);
        assert!(td.checks[0].validated);
        assert!(td.checks[0].expr.any(&mut |e: &BoundExpr| matches!(e.kind, ExprKind::InputRef(0))));
        assert!(!td.checks[0].expr.any(&mut |e: &BoundExpr| matches!(e.kind, ExprKind::Column(_))));
        Ok(())
    }

    #[test]
    fn bound_expr_cache_hits_and_invalidates_on_ddl_version() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = make_table(
            &mut kv,
            &env,
            "t_ir_cache",
            vec![ColumnSpec::new("a", TypeId::INT4)],
            Vec::new(),
        )?;
        let stored = StoredExpr::new("(a > 0)");
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let se1 = session(env.clone(), &guc, &services, &rng);

        let before = BOUND_EXPR_CACHE.with(|c| {
            let st = c.borrow();
            (st.hits.get(), st.misses.get())
        });
        let _first = bind_stored_text(&se1, &stored, t)?;
        let _second = bind_stored_text(&se1, &stored, t)?;
        let after_two = BOUND_EXPR_CACHE.with(|c| {
            let st = c.borrow();
            (st.hits.get(), st.misses.get())
        });
        assert_eq!(after_two.1, before.1 + 1, "first bind should miss");
        assert_eq!(after_two.0, before.0 + 1, "second bind at same version should hit");

        // Changing stored.casts with identical SQL must miss.
        let mut altered_casts = stored.clone();
        altered_casts.casts.push(pgarbor_catalog::model::StoredCast {
            source: TypeId::INT4.oid,
            target: TypeId::INT8.oid,
            func: 0,
            context: b'i',
            method: b'b',
        });
        let _third = bind_stored_text(&se1, &altered_casts, t)?;
        let after_cast_change = BOUND_EXPR_CACHE.with(|c| c.borrow().misses.get());
        assert_eq!(after_cast_change, after_two.1 + 1, "cast change must miss");

        // Changing stored.depends_on with identical SQL must miss.
        let mut altered_deps = stored.clone();
        altered_deps.depends_on.push(pgarbor_catalog::model::ObjectAddress::relation(t));
        let _dep_miss = bind_stored_text(&se1, &altered_deps, t)?;
        let after_dep_change = BOUND_EXPR_CACHE.with(|c| c.borrow().misses.get());
        assert_eq!(after_dep_change, after_cast_change + 1, "depends_on change must miss");

        // Timestamp-sensitive SQL bypasses cache completely.
        let ts_stored = StoredExpr::new("('now'::timestamp IS NOT NULL)");
        let _ts1 = bind_stored_text(&se1, &ts_stored, t)?;
        let _ts2 = bind_stored_text(&se1, &ts_stored, t)?;
        let after_ts = BOUND_EXPR_CACHE.with(|c| {
            let st = c.borrow();
            (st.hits.get(), st.misses.get())
        });
        assert_eq!(after_ts.0, after_two.0, "timestamp-sensitive expr must not hit");
        assert_eq!(after_ts.1, after_dep_change, "timestamp-sensitive expr must bypass cache");

        // DDL version bump invalidates automatically.
        let (_, env2) = testing::run(&mut kv, &env, |x| {
            x.add_column(t, &ColumnSpec::new("b", TypeId::INT4), false).map(|_| ())
        })?;
        assert_ne!(env.snapshot().version(), env2.snapshot().version());
        let se2 = session(env2, &guc, &services, &rng);
        let _fourth = bind_stored_text(&se2, &stored, t)?;
        let after_ddl = BOUND_EXPR_CACHE.with(|c| c.borrow().misses.get());
        assert_eq!(after_ddl, after_dep_change + 1, "DDL bump must miss");
        Ok(())
    }

    #[test]
    fn table_desc_cache_handles_ddl_io_uncommitted_rollback_and_renamed_labels() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = make_table(
            &mut kv,
            &env,
            "t_td_cache",
            vec![ColumnSpec::new("a", TypeId::INT4)],
            Vec::new(),
        )?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let mut txn = MemTxn::new();

        // Hit across separate statements at the same committed version and IoConfig.
        let cx1 = ExecContext::new(&mut txn, session(env.clone(), &guc, &services, &rng));
        let d1 = table_desc(&cx1, t)?;
        let cx2 = ExecContext::new(&mut txn, session(env.clone(), &guc, &services, &rng));
        let d2 = table_desc(&cx2, t)?;
        assert!(Rc::ptr_eq(&d1, &d2), "second statement should hit TableDescCache");

        // SET DateStyle / TimeZone invalidates (different IoConfig).
        let mut io_dmy = IoConfig::default();
        io_dmy.date_order = pgarbor_types::context::DateOrder::Dmy;
        let se_dmy = SessionEnv::new(env.clone(), io_dmy, &guc, &services, &rng, 0, 0);
        let cx_dmy = ExecContext::new(&mut txn, se_dmy);
        let d_dmy = table_desc(&cx_dmy, t)?;
        assert!(!Rc::ptr_eq(&d1, &d_dmy), "DateStyle change must miss");

        let mut io_tz = IoConfig::default();
        io_tz.time_zone = pgarbor_types::context::TimeZoneSetting::Fixed { name: "+01:00".into(), secs_east: 3600 };
        let se_tz = SessionEnv::new(env.clone(), io_tz, &guc, &services, &rng, 0, 0);
        let cx_tz = ExecContext::new(&mut txn, se_tz);
        let d_tz = table_desc(&cx_tz, t)?;
        assert!(!Rc::ptr_eq(&d1, &d_tz), "TimeZone change must miss");

        // Uncommitted DDL (over != 0) bypasses TableDescCache.
        let mut uncommitted_data = env.snapshot().data().clone();
        let mut uncommitted_ver = env.snapshot().version();
        uncommitted_ver.counter += 1;
        uncommitted_ver.stamp += 10;
        uncommitted_ver.over = env.snapshot().version().stamp.max(1);
        if let Some(rel) = uncommitted_data.relations.get_mut(&t) {
            let mut tmp_col = rel.columns[0].clone();
            tmp_col.attnum = 2;
            tmp_col.name = "tmp_col".into();
            rel.columns.push(tmp_col);
        }
        let uncommitted_snap = CatalogSnapshot::build(uncommitted_ver, uncommitted_data)?;
        let uncommitted_se = session(env.with_snapshot(uncommitted_snap), &guc, &services, &rng);
        assert!(!table_desc_cacheable(&uncommitted_se, t), "over != 0 must bypass");
        let cx_unc = ExecContext::new(&mut txn, uncommitted_se);
        let d_unc = table_desc(&cx_unc, t)?;
        assert_eq!(d_unc.ncols(), 2);

        // Rollback to committed env reuses original committed descriptor (1 column).
        let cx_rb = ExecContext::new(&mut txn, session(env.clone(), &guc, &services, &rng));
        let d_rb = table_desc(&cx_rb, t)?;
        assert!(Rc::ptr_eq(&d1, &d_rb), "rollback should see original committed TableDesc");
        assert_eq!(d_rb.ncols(), 1);

        // Committed DDL bump invalidates TableDescCache.
        let (_, env2) = testing::run(&mut kv, &env, |x| {
            x.add_column(t, &ColumnSpec::new("b", TypeId::INT4), false).map(|_| ())
        })?;
        let cx_ddl = ExecContext::new(&mut txn, session(env2.clone(), &guc, &services, &rng));
        let d_ddl = table_desc(&cx_ddl, t)?;
        assert_eq!(d_ddl.ncols(), 2);
        assert!(!Rc::ptr_eq(&d1, &d_ddl));

        // Non-empty renamed_labels bypasses TableDescCache.
        let mut enum_oid = 0;
        let (_, env_enum) = testing::run(&mut kv, &env2, |x| {
            let spec = pgarbor_catalog::ddl::spec::CreateEnumSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: "mood_td".into(),
                owner: env2.current_user(),
                labels: vec!["ok".into()],
            };
            enum_oid = x.create_enum(&spec)?;
            Ok(())
        })?;
        let (_, env_renamed) = testing::run(&mut kv, &env_enum, |x| {
            x.rename_enum_value(enum_oid, "ok", "good")
        })?;
        let with_renames = env_enum
            .clone()
            .with_transaction_catalog(Some(env_renamed.snapshot().clone()), true);
        assert!(!with_renames.renamed_labels().is_empty(), "renamed_labels should be non-empty");
        let se_ren = session(with_renames, &guc, &services, &rng);
        assert!(!table_desc_cacheable(&se_ren, t), "renamed_labels must bypass");
        Ok(())
    }

    #[test]
    fn cache_keys_isolate_user_and_temp_namespace_and_prune_dead_weak_entries() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = make_table(
            &mut kv,
            &env,
            "t_cache_iso",
            vec![ColumnSpec::new("a", TypeId::INT4)],
            Vec::new(),
        )?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let shapes = env.shared_record_shapes();

        // TableDescCacheKey includes current_user and temp_namespace.
        let se_u1 = session(env.clone(), &guc, &services, &rng);
        let k_u1 = table_desc_cache_key(&se_u1, &shapes, t);
        let env_u2 = CatalogEnv::with_resolved(env.snapshot().clone(), env.path().clone(), 999);
        let se_u2 = session(env_u2, &guc, &services, &rng);
        let k_u2 = table_desc_cache_key(&se_u2, &shapes, t);
        assert_ne!(k_u1, k_u2, "current_user must differentiate TableDescCacheKey");

        let path = pgarbor_catalog::SearchPath::parse("public")?;
        let env_tmp = env.clone().with_temp_namespace(pgarbor_catalog::builtin::PUBLIC_NAMESPACE, &path)?;
        let se_tmp = session(env_tmp, &guc, &services, &rng);
        let k_tmp = table_desc_cache_key(&se_tmp, &shapes, t);
        assert_eq!(k_tmp.temp_namespace, Some(pgarbor_catalog::builtin::PUBLIC_NAMESPACE));
        assert_ne!(k_u1, k_tmp, "temp_namespace must differentiate TableDescCacheKey");

        // BoundExprCache bypasses when nested inside another stored-text bind.
        let stored = StoredExpr::new("(a > 0)");
        let before = BOUND_EXPR_CACHE.with(|c| {
            let st = c.borrow();
            (st.hits.get(), st.misses.get())
        });
        {
            let _nested = StoredTextGuard::enter();
            let _ = bind_stored_text(&se_u1, &stored, t)?;
        }
        let after_nested = BOUND_EXPR_CACHE.with(|c| {
            let st = c.borrow();
            (st.hits.get(), st.misses.get())
        });
        assert_eq!(after_nested, before, "nested stored-text bind must bypass BoundExprCache");

        // BoundExprCache bypasses when renamed_labels is non-empty.
        let mut enum_oid = 0;
        let (_, env_enum) = testing::run(&mut kv, &env, |x| {
            let spec = pgarbor_catalog::ddl::spec::CreateEnumSpec {
                namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
                name: "mood_expr".into(),
                owner: env.current_user(),
                labels: vec!["ok".into()],
            };
            enum_oid = x.create_enum(&spec)?;
            Ok(())
        })?;
        let (_, env_renamed) = testing::run(&mut kv, &env_enum, |x| {
            x.rename_enum_value(enum_oid, "ok", "good")
        })?;
        let with_renames = env_enum
            .clone()
            .with_transaction_catalog(Some(env_renamed.snapshot().clone()), true);
        let se_ren = session(with_renames, &guc, &services, &rng);
        let _ = bind_stored_text(&se_ren, &stored, t)?;
        let after_ren = BOUND_EXPR_CACHE.with(|c| {
            let st = c.borrow();
            (st.hits.get(), st.misses.get())
        });
        assert_eq!(after_ren, before, "renamed_labels must bypass BoundExprCache");

        // Dead Weak entries are pruned before live entries are evicted.
        let mut cache = TableDescCache::new();
        let live_owner = Arc::new(RecordShapes::default());
        let dummy_desc = Rc::new(build_table_desc(&se_u1, t)?);
        let live_key = TableDescCacheKey { rel_oid: 1, ..k_u1 };
        cache.insert(live_key, Arc::downgrade(&live_owner), IoConfig::default(), Vec::new(), Rc::clone(&dummy_desc));
        for i in 0..TABLE_DESC_CACHE_MAX {
            let dead_owner = Arc::new(RecordShapes::default());
            let k = TableDescCacheKey { rel_oid: 1000 + i as Oid, ..k_u1 };
            cache.insert(k, Arc::downgrade(&dead_owner), IoConfig::default(), Vec::new(), Rc::clone(&dummy_desc));
            drop(dead_owner);
        }
        assert!(cache.get(&live_key, &live_owner, &IoConfig::default(), &[]).is_some(), "live entry must survive dead-entry pruning");
        assert!(cache.map.len() < TABLE_DESC_CACHE_MAX, "dead weak entries should be pruned");
        Ok(())
    }
}
