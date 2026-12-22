//! Relation and database sizes (PG `utils/adt/dbsize.c`).
//!
//! PGArbor keeps rows in its own tree, shared between branches, so a relation has no file of its own to
//! measure. The size reported is the one PostgreSQL's pages would need for the rows the statement sees
//! (`pgarbor_types::physical`): what `VACUUM FULL` would leave behind. Space of deleted rows and the
//! free-space and visibility maps are therefore never counted.
//!
//! Every call reads the relation. The indexes of the system catalogs are not stored: asking for the size
//! of one is 0A000, and `pg_database_size` leaves them out, as it does the catalogs that are not
//! materialized.
use pgarbor_catalog::errors::database_does_not_exist;
use pgarbor_catalog::model::{IndexMethod, Persistence, RelKind};
use pgarbor_catalog::vrel::{self, ScanContext, ScanRequest};
use pgarbor_catalog::{builtin, CatalogEnv};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::physical::{
    btree_pages, needs_toast_table, toast_chunks, toast_pages, tuple_size, value_size, HeapLayout,
    StoredColumn, PAGE_SIZE,
};
use pgarbor_types::{Datum, TypeId};

use crate::eval;
use crate::exec_session::ExecSessionInfo;
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{self, TableDesc};

pub(crate) const NAMES: &[&str] =
    &["pg_relation_size", "pg_table_size", "pg_indexes_size", "pg_total_relation_size", "pg_database_size"];

/// The indexes a size includes. Only those are measured: that evaluates their expressions and predicates.
#[derive(Clone, Copy)]
enum Indexes {
    None,
    One(Oid),
    All,
}

/// Pages of one table.
#[derive(Clone, Default)]
struct Pages {
    heap: u32,
    toast: u32,
    /// By index OID, in catalog order.
    indexes: Vec<(Oid, u32)>,
}

impl Pages {
    fn index_total(&self) -> u32 {
        self.indexes.iter().fold(0, |sum, (_, pages)| sum.saturating_add(*pages))
    }
}

pub(crate) fn call(ex: &mut Executor, name: &str, args: &[Datum]) -> Result<Datum> {
    if name == "pg_database_size" {
        return database_size(ex, args);
    }
    let oid = args.first().and_then(Datum::as_oid).ok_or_else(|| PgError::internal("missing relation argument"))?;
    let fork = match args.get(1).and_then(Datum::as_str) {
        None => "main",
        Some(fork @ ("main" | "fsm" | "vm" | "init")) => fork,
        Some(_) => {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid fork name")
                .with_hint("Valid fork names are \"main\", \"fsm\", \"vm\", and \"init\"."))
        }
    };
    let Some((_, _, kind)) = ex.cx.se.env.snapshot().class_identity(oid) else {
        return Ok(Datum::Null);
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
            let t = table_pages(ex, oid, indexes)?;
            match name {
                "pg_relation_size" => t.heap,
                "pg_table_size" => t.heap.saturating_add(t.toast),
                "pg_indexes_size" => t.index_total(),
                _ => t.heap.saturating_add(t.toast).saturating_add(t.index_total()),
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
    Ok(u64::from(has_toast_table(&ex.se().env, &td)?))
}

fn has_toast_table(env: &CatalogEnv, td: &TableDesc) -> Result<bool> {
    let live: Vec<StoredColumn> = td.cols.iter().filter(|c| !c.dropped).map(StoredColumn::from).collect();
    needs_toast_table(env, &live)
}

fn bytes(pages: u64) -> Datum {
    Datum::Int8(i64::try_from(pages.saturating_mul(PAGE_SIZE as u64)).unwrap_or(i64::MAX))
}

fn index_pages(ex: &mut Executor, oid: Oid) -> Result<u32> {
    let Some(table) = ex.cx.se.env.snapshot().index(oid).map(|i| i.table) else {
        return Err(PgError::unimplemented("CAT-49", "size of a system catalog index"));
    };
    let pages = table_pages(ex, table, Indexes::One(oid))?;
    pages
        .indexes
        .iter()
        .find_map(|(index, pages)| (*index == oid).then_some(*pages))
        .ok_or_else(|| PgError::internal(format!("index {oid} is missing from its table")))
}

fn table_pages(ex: &mut Executor, oid: Oid, indexes: Indexes) -> Result<Pages> {
    if builtin::system_rel(oid).is_some() {
        return catalog_pages(ex, oid);
    }
    let td = tabledesc::build_table_desc(ex.se(), oid)?;
    // Each column's `attstorage` decides what may be compressed or moved out of the row.
    let columns: Vec<StoredColumn> = td.cols.iter().map(StoredColumn::from).collect();
    let has_toast = has_toast_table(&ex.se().env, &td)?;
    let fillfactor = ex.se().env.snapshot().relation(oid).map_or(100, |r| fillfactor(&r.options));
    let mut layout = HeapLayout::new(fillfactor);
    let mut chunks = 0;
    let measured: Vec<usize> = (0..td.indexes.len())
        .filter(|&i| match indexes {
            Indexes::None => false,
            Indexes::One(index) => td.indexes[i].oid == index,
            Indexes::All => true,
        })
        .collect();
    // Entries and total key bytes of each measured index.
    let mut keys = vec![(0u64, 0u64); measured.len()];
    let mut cursor = HeapCursor::new(oid);
    let mut ticks = 0u32;
    while let Some((_, row)) = cursor.next(ex, &td, None)? {
        ex.tick(&mut ticks)?;
        layout.place(tuple_size(&ex.se().env, &columns, &row)?);
        if has_toast {
            chunks += toast_chunks(&ex.se().env, &columns, &row)?;
        }
        for (&i, total) in measured.iter().zip(&mut keys) {
            if let Some(size) = entry_size(ex, &td, i, &row)? {
                *total = (total.0 + 1, total.1 + size);
            }
        }
    }
    let indexes = measured.iter().zip(&keys).map(|(&i, (entries, size))| {
        let average = usize::try_from(size / (*entries).max(1)).unwrap_or(usize::MAX);
        (td.indexes[i].oid, btree_pages(*entries, average))
    });
    Ok(Pages {
        heap: layout.pages(),
        toast: if has_toast { toast_pages(chunks) } else { 0 },
        indexes: indexes.collect(),
    })
}

/// Bytes of the values `row` contributes to index `i` of `td`, or `None` when a partial index leaves it out.
fn entry_size(ex: &mut Executor, td: &TableDesc, i: usize, row: &[Datum]) -> Result<Option<u64>> {
    let idx = &td.indexes[i];
    if let Some(p) = &idx.predicate {
        if eval::eval(ex, p, row)? != Datum::Bool(true) {
            return Ok(None);
        }
    }
    let mut size = 0;
    for key in idx.keys.iter().chain(&idx.include) {
        let value = match (&key.expr, key.column) {
            (Some(e), _) => eval::eval(ex, e, row)?,
            (None, Some(attnum)) => {
                usize::try_from(attnum - 1).ok().and_then(|i| row.get(i)).cloned().unwrap_or(Datum::Null)
            }
            (None, None) => Datum::Null,
        };
        if !value.is_null() {
            size += value_size(&ex.se().env, key.ty.oid, &value)? as u64;
        }
    }
    Ok(Some(size))
}

fn fillfactor(options: &[String]) -> u32 {
    options.iter().find_map(|o| o.strip_prefix("fillfactor=")).and_then(|v| v.parse().ok()).unwrap_or(100)
}

/// A system catalog, whose rows are produced on demand. One that PGArbor has no rows for is empty.
fn catalog_pages(ex: &mut Executor, oid: Oid) -> Result<Pages> {
    let Some(rel) = builtin::system_rel(oid).filter(|_| vrel::lookup(oid).is_some()) else {
        return Ok(Pages::default());
    };
    let types: Vec<TypeId> = rel.columns.iter().map(|c| TypeId::of(c.type_oid)).collect();
    let rows = match crate::large_object::catalog_rows(&*ex.cx.txn, oid)? {
        Some(rows) => rows,
        None => {
            let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
            let ctx = ScanContext { env: &ex.cx.se.env, session: &info, io_config: &ex.cx.se.io };
            vrel::scan(&ctx, oid, &ScanRequest::all())?
        }
    };
    let env: &CatalogEnv = &ex.se().env;
    let mut layout = HeapLayout::new(100);
    for row in &rows {
        layout.place(tuple_size(env, &types, row)?);
    }
    Ok(Pages { heap: layout.pages(), ..Pages::default() })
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
    if db.oid != ex.cx.se.env.database() {
        return Err(PgError::unimplemented("CAT-49", "size of a database other than the current one"));
    }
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
        let t = table_pages(ex, oid, Indexes::All)?;
        total += u64::from(t.heap) + u64::from(t.toast) + u64::from(t.index_total());
        total += toast_init_fork(ex, oid)? + indexes_init_forks(&ex.cx.se.env, oid);
    }
    Ok(bytes(total))
}
