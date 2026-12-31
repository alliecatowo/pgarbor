//! System catalog, database, and tablespace sizing helpers for [`super`].

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::errors::database_does_not_exist;
use pgarbor_catalog::model::RelKind;
use pgarbor_catalog::vrel::{self, ScanContext, ScanRequest};
use pgarbor_catalog::{builtin, CatalogEnv, CatalogSnapshot};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::physical::{btree_pages, tuple_size, value_size, HeapLayout};
use pgarbor_types::{Datum, TypeId};

use super::{bytes, indexes_init_forks, init_fork, table_pages, toast_init_fork, Indexes, Pages};
use crate::exec_session::ExecSessionInfo;
use crate::relsize_other_db::{load_other_database, with_loaded_database};
use crate::runtime::Executor;

const GLOBAL_TABLESPACE: Oid = 1664;
const PG_READ_ALL_STATS: Oid = 3375;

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
pub(super) fn catalog_pages(ex: &mut Executor, oid: Oid, indexes: Indexes, include_heap: bool) -> Result<Pages> {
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
pub(super) fn tablespace_size(ex: &mut Executor, args: &[Datum]) -> Result<Datum> {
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
pub(super) fn database_size(ex: &mut Executor, args: &[Datum]) -> Result<Datum> {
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
