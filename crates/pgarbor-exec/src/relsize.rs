//! Relation and database sizes (PG `utils/adt/dbsize.c`).
//!
//! PGArbor keeps rows in its own tree, shared between branches, so a relation has no file of its own to
//! measure. The size reported is the one PostgreSQL's pages would have for the rows the statement sees
//! (`pgarbor_types::physical`), with the space of dead rows and the pages VACUUM emptied
//! ([`crate::heap_space`]). The free-space and visibility maps are not counted.
//!
//! Every call reads the relation. The indexes of the system catalogs are not stored: asking for the size
//! of one is 0A000, and `pg_database_size` leaves them out, as it does the catalogs that are not
//! materialized.
use pgarbor_catalog::errors::database_does_not_exist;
use pgarbor_catalog::model::{GeneratedKind, RelKind};
use pgarbor_catalog::vrel::{self, ScanContext, ScanRequest};
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::{builtin, CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::physical::{needs_toast_table, stored_row, tuple_size, value_size, HeapLayout, StoredColumn, PAGE_SIZE};
use pgarbor_types::{Datum, TypeId};

use crate::eval;
use crate::exec_session::ExecSessionInfo;
use crate::context::SessionEnv;
use crate::heap_space::{stored_columns, Survey};
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{self, TableDesc};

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
    let main_fork = match args.get(1).and_then(Datum::as_str) {
        None | Some("main") => true,
        Some("fsm" | "vm" | "init") => false,
        Some(_) => {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid fork name")
                .with_hint("Valid fork names are \"main\", \"fsm\", \"vm\", and \"init\"."))
        }
    };
    let Some((_, _, kind)) = ex.cx.se.env.snapshot().class_identity(oid) else {
        return Ok(Datum::Null);
    };
    if !main_fork {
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
    Ok(bytes(u64::from(pages)))
}

fn bytes(pages: u64) -> Datum {
    Datum::Int8(i64::try_from(pages.saturating_mul(PAGE_SIZE as u64)).unwrap_or(i64::MAX))
}

fn index_pages(ex: &mut Executor, oid: Oid) -> Result<u32> {
    let Some((table, valid)) = ex.cx.se.env.snapshot().index(oid).map(|i| (i.table, i.valid)) else {
        return Err(PgError::unimplemented("CAT-49", "size of a system catalog index"));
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
    let pages = table_pages(ex, table, Indexes::One(oid))?;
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
    Ok(table_pages(ex, owner, Indexes::None)?.toast)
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

fn table_pages(ex: &mut Executor, oid: Oid, indexes: Indexes) -> Result<Pages> {
    if builtin::system_rel(oid).is_some() {
        return catalog_pages(ex, oid);
    }
    let td = tabledesc::build_table_desc(ex.se(), oid)?;
    let columns = stored_columns(&td);
    let has_toast = has_toast_table(ex.se(), &td)?;
    let mut survey = Survey::open(ex.cx, &td)?;
    let measured: Vec<usize> = (0..td.indexes.len())
        .filter(|&i| match indexes {
            Indexes::None => false,
            Indexes::One(index) => td.indexes[i].oid == index,
            Indexes::All => true,
        })
        .collect();
    // Entries and total key bytes of each measured index.
    let mut keys = vec![(0u64, 0u64); measured.len()];
    let mut cursor = HeapCursor::by_rowid(oid);
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, &td, None)? {
        ex.tick(&mut ticks)?;
        let written = crate::toast::columns_as_written(&columns, &cursor.long_values);
        let (size, external) = stored_row(&ex.se().env, &written, &row)?;
        survey.row(ex.cx, rowid, size, &external)?;
        for (&i, total) in measured.iter().zip(&mut keys) {
            if let Some(size) = entry_size(ex, &td, i, &row)? {
                *total = (total.0 + 1, total.1 + size);
            }
        }
    }
    let space = survey.finish(ex.cx)?;
    let indexes = measured.iter().zip(&keys).map(|(&i, (entries, size))| {
        let idx = &td.indexes[i];
        let average = usize::try_from(size / (*entries).max(1)).unwrap_or(usize::MAX);
        Ok((idx.oid, space.index_pages(ex.cx, idx, *entries, average)?))
    });
    Ok(Pages {
        heap: space.pages,
        toast: if has_toast { space.toast_pages() } else { (0, 0) },
        indexes: indexes.collect::<Result<_>>()?,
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

/// A system catalog, whose rows are produced on demand. One that PGArbor has no rows for is empty.
fn catalog_pages(ex: &mut Executor, oid: Oid) -> Result<Pages> {
    let Some(rel) = builtin::system_rel(oid).filter(|_| vrel::lookup(oid).is_some()) else {
        return Ok(Pages::default());
    };
    let types: Vec<TypeId> = rel.columns.iter().map(|c| TypeId::of(c.type_oid)).collect();
    let rows = match crate::large_object::catalog_rows(&crate::large_object::AsOfStatement::latest(&*ex.cx.txn), oid)? {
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
            total += table_pages(ex, oid, Indexes::All)?.total();
        }
        return Ok(bytes(total));
    }
    // What other databases keep in `pg_default` is not counted, as `pg_database_size` cannot tell it.
    if space.oid >= pgarbor_common::FIRST_NORMAL_OID {
        let elsewhere = crate::tablespace::databases_in(ex.cx, space.oid)?;
        if elsewhere.iter().any(|d| d.as_oid() != Some(current)) {
            return Err(PgError::unimplemented("CAT-49", "size of a tablespace that another database uses"));
        }
    }
    let mut total = if space.oid == home { database_pages(ex, &snap)? } else { 0 };
    let data = snap.data();
    for r in data.relations.values().filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView)) {
        if r.tablespace == 0 && !data.indexes.values().any(|i| i.table == r.oid && i.tablespace != 0) {
            continue;
        }
        let pages = table_pages(ex, r.oid, Indexes::All)?;
        let table = (r.tablespace, u64::from(pages.heap) + u64::from(pages.toast_total()));
        let indexes = pages.indexes.iter().map(|(i, n)| (data.indexes.get(i).map_or(0, |i| i.tablespace), u64::from(*n)));
        for (at, pages) in std::iter::once(table).chain(indexes) {
            if space.oid == home && at != 0 {
                total = total.saturating_sub(pages);
            } else if at == space.oid {
                total += pages;
            }
        }
    }
    Ok(bytes(total))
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
    if db.oid != ex.cx.se.env.database() {
        return Err(PgError::unimplemented("CAT-49", "size of a database other than the current one"));
    }
    Ok(bytes(database_pages(ex, &snap)?))
}

/// The pages of every relation of the current database, catalogs included.
fn database_pages(ex: &mut Executor, snap: &CatalogSnapshot) -> Result<u64> {
    let data = snap.data();
    // Sequences take one page each.
    let mut total = data.sequences.len() as u64;
    let tables = data.relations.values().filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView)).map(|r| r.oid);
    // Catalogs PGArbor does not materialize hold no rows here; asking for one of them alone is 0A000.
    let catalogs = builtin::SYSTEM_RELS
        .iter()
        .filter(|r| r.kind == b'r' && vrel::unsupported::UNSUPPORTED_RELATIONS.iter().all(|u| u.0 != r.oid))
        .map(|r| r.oid);
    for oid in tables.chain(catalogs) {
        total += table_pages(ex, oid, Indexes::All)?.total();
    }
    Ok(total)
}
