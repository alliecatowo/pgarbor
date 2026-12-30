//! `ANALYZE` on a foreign table (PG `analyze.c`, `contrib/file_fdw/file_fdw.c`).
use pgarbor_catalog::ddl::foreign::{self, Handler};
use pgarbor_catalog::model::ObjKind;
use pgarbor_catalog::persist::keys::object_key;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Result, SqlState};
use pgarbor_sql::ir::BoundVacuum;
use pgarbor_types::physical::value_size;
use pgarbor_types::{Datum, TypeEnv};

use super::{analyze_rows, check_columns, column_specs, info, sample_size, store, warning, Rows, Sampler, VacuumWork};
use crate::context::ExecContext;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{self, TableDesc};
use crate::{error, fdw};

/// Approximate tuple header overhead used when estimating pages for remote FDWs.
const TUPLE_HEADER_BYTES: u64 = 24;

/// Execute `ANALYZE` on a foreign table through its wrapper's handler (`FDW-1`).
pub(super) fn analyze_foreign(
    cx: &mut ExecContext,
    v: &BoundVacuum,
    work: &VacuumWork,
    snap: &CatalogSnapshot,
) -> Result<()> {
    let oid = work.relation;
    let Some(handler) = foreign::table_handler(snap, oid) else {
        return Err(foreign::no_access(snap, oid));
    };
    fdw::require_host()?;
    let rel = snap.relation(oid).ok_or_else(|| error::relation_vanished(oid))?;
    // PG `file_fdw.c` `fileAnalyzeForeignTable` returns false for `program` tables.
    if handler == Handler::File && fdw::file::is_program(cx, oid) {
        warning(cx, SqlState::WARNING, format!("skipping \"{}\" --- cannot analyze this foreign table", rel.name));
        return Ok(());
    }
    check_columns(&rel.name, rel, &work.columns)?;
    let schema = snap.namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default();
    if v.verbose.is_some() {
        info(cx, format!("analyzing \"{schema}.{}\"", rel.name));
    }
    let started = std::time::Instant::now();
    // PG `do_analyze_rel`: run FDW scan and expression evaluation as the table owner in a security-restricted op.
    let (total, sample_len, pages, columns, extended) =
        crate::ctas::with_restricted_search_path(cx, rel.owner, true, |cx| {
            let td = tabledesc::foreign_table_desc(&cx.se, oid)?;
            let specs = column_specs(cx, &td, &work.columns, false)?;
            let want = sample_size(cx, &td, &specs, None);
            let (mut source, _) = fdw::open_scan(cx, oid, None)?;
            let mut sampler = Sampler::new(want, u64::from(oid));
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            let mut ticks = 0u32;
            let mut slot = 0u64;
            while let Some(row) = source.next(&mut ex)? {
                ex.tick(&mut ticks)?;
                slot += 1;
                sampler.push(slot, row, None);
            }
            let (rows, total) = sampler.finish();
            let sample_len = rows.len();
            let pages = match handler {
                // PG `file_fdw.c` clamps `totalpages` to at least 1 even for an empty file.
                Handler::File => fdw::file::file_pages(cx, oid).max(1),
                Handler::Postgres => estimate_pages(&cx.se.env, &td, &rows, total)?,
            };
            let data = Rows { rows, total, pages, dead_rows: 0, space: None };
            let (columns, extended) = analyze_rows(cx, &td, &specs, data, false)?;
            Ok((total, sample_len, pages, columns, extended))
        })?;
    let counted_at = cx.txn.rows_written(oid)?;
    let pages_i32 = i32::try_from(pages).unwrap_or(i32::MAX);
    store::store(cx, oid, |s| {
        s.tuples = total as f32;
        s.pages = pages_i32;
        s.counted_at = counted_at;
        columns.into_iter().for_each(|c| s.put_column(c));
        extended.into_iter().for_each(|e| s.put_extended(e));
    })?;
    if let Some(database) = &v.verbose {
        let (noun, sep) = match handler {
            Handler::File => ("file", ';'),
            Handler::Postgres => ("table", ','),
        };
        info(cx, format!("\"{}\": {noun} contains {total} rows{sep} {sample_len} rows in sample", rel.name));
        let elapsed = started.elapsed().as_secs_f64();
        info(
            cx,
            format!(
                "finished analyzing table \"{database}.{schema}.{}\"\n\
                 avg read rate: 0.000 MB/s, avg write rate: 0.000 MB/s\n\
                 buffer usage: 0 hits, 0 reads, 0 dirtied\n\
                 WAL usage: 0 records, 0 full page images, 0 bytes, 0 buffers full\n\
                 system usage: CPU: user: 0.00 s, system: 0.00 s, elapsed: {elapsed:.2} s",
                rel.name
            ),
        );
    }
    if let Some(stats) = cx.txn.stats() {
        let elapsed = i64::try_from(started.elapsed().as_micros()).unwrap_or(i64::MAX);
        stats.analyzed(oid, i64::try_from(total).unwrap_or(i64::MAX), 0, elapsed);
    }
    if !cx.txn.wait_for_inplace_update(&object_key(ObjKind::Relation, oid))? {
        return Ok(());
    }
    if cx.se.env.snapshot().has_stale_class_flags(oid) {
        let own = crate::ddl_driver::own_relation(cx, oid)?;
        crate::ddl_driver::with_parallel_ddl(cx, true, |cx| {
            if own || (cx.txn.try_lock_ddl(false)? && !cx.txn.catalog_moved_on()?) {
                crate::ddl_driver::run_ddl(cx, move |d| d.clear_sticky_flags(oid))?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Estimate relation pages from sampled row byte widths (`0` when empty, `>= 1` when non-empty).
fn estimate_pages(env: &dyn TypeEnv, td: &TableDesc, rows: &[Vec<Datum>], total: usize) -> Result<u32> {
    if total == 0 {
        return Ok(0);
    }
    if rows.is_empty() {
        return Ok(1);
    }
    let mut bytes = 0u64;
    for row in rows {
        bytes = bytes.saturating_add(TUPLE_HEADER_BYTES);
        for (col, val) in td.cols.iter().zip(row) {
            if !col.dropped && !val.is_null() {
                bytes = bytes.saturating_add(value_size(env, col.ty.oid, val)? as u64);
            }
        }
    }
    let avg_row = bytes / rows.len() as u64;
    let total_bytes = avg_row.saturating_mul(total as u64);
    Ok(u32::try_from(total_bytes.saturating_add(8191) / 8192).unwrap_or(u32::MAX).max(1))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pgarbor_catalog::builtin::PUBLIC_NAMESPACE;
    use pgarbor_catalog::ddl::ext_spec::QName;
    use pgarbor_catalog::ddl::foreign::{ForeignDdl, OptionAction, OptionChange};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, ForeignTableSpec};
    use pgarbor_catalog::model::{Persistence, RelKind};
    use pgarbor_catalog::testing;
    use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
    use pgarbor_sql::ir::{BoundVacuum, VacuumTarget};
    use pgarbor_types::{Datum, IoConfig, TypeId};

    use super::super::exec_vacuum;
    use super::estimate_pages;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::tabledesc;

    fn opt(name: &str, value: &str) -> OptionChange {
        OptionChange { action: OptionAction::Add, name: name.to_string(), value: value.to_string() }
    }

    fn qname(name: &str) -> QName {
        QName { schema: None, name: name.to_string() }
    }

    fn vacuum_cmd(oid: Oid, vacuum: bool, verbose: Option<&str>, columns: Vec<&str>) -> BoundVacuum {
        BoundVacuum {
            vacuum,
            analyze: true,
            full: false,
            skip_locked: false,
            only_database_stats: false,
            freeze: false,
            skip_database_stats: false,
            process_main: true,
            process_toast: true,
            truncate: None,
            index_cleanup: None,
            parallel_workers: 0,
            verbose: verbose.map(str::to_string),
            targets: vec![VacuumTarget {
                relation: oid,
                only: false,
                columns: columns.into_iter().map(str::to_string).collect(),
            }],
        }
    }

    fn setup_file_fdw() -> Result<(tempfile::TempDir, pgarbor_catalog::CatalogEnv, Oid, Oid, Oid, Oid)> {
        let dir = tempfile::tempdir().map_err(|e| PgError::internal(e.to_string()))?;
        let csv_path = dir.path().join("sample.csv");
        let empty_path = dir.path().join("empty.csv");
        std::fs::write(&csv_path, "1,alpha\n2,\n3,gamma\n").map_err(|e| PgError::internal(e.to_string()))?;
        std::fs::write(&empty_path, "").map_err(|e| PgError::internal(e.to_string()))?;

        let (mut kv, env) = testing::bootstrapped()?;
        let (mut ft, mut ft_empty, mut ft_prog, mut ft_nh) = (0, 0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let plan = t
                .plan_extension(false, "file_fdw", None, None, false)?
                .ok_or_else(|| PgError::internal("file_fdw plan missing"))?;
            let _ = t.install_extension(&plan)?;
            let fw = ForeignDdl::CreateWrapper {
                name: "file_fdw".to_string(),
                handler: Some(qname("file_fdw_handler")),
                validator: None,
                options: Vec::new(),
            };
            let _ = t.run_foreign(&fw)?;
            let srv = ForeignDdl::CreateServer {
                if_not_exists: false,
                name: "fs".to_string(),
                server_type: None,
                version: None,
                wrapper: "file_fdw".to_string(),
                options: Vec::new(),
            };
            let _ = t.run_foreign(&srv)?;
            let nh_fw = ForeignDdl::CreateWrapper {
                name: "nohandler".to_string(),
                handler: None,
                validator: None,
                options: Vec::new(),
            };
            let _ = t.run_foreign(&nh_fw)?;
            let nh_srv = ForeignDdl::CreateServer {
                if_not_exists: false,
                name: "ns".to_string(),
                server_type: None,
                version: None,
                wrapper: "nohandler".to_string(),
                options: Vec::new(),
            };
            let _ = t.run_foreign(&nh_srv)?;

            let make = |t: &mut pgarbor_catalog::CatalogTxn, name: &str, server: &str, options: Vec<OptionChange>| -> Result<Oid> {
                let spec = CreateTableSpec {
                    namespace: PUBLIC_NAMESPACE,
                    name: name.to_string(),
                    owner: 10,
                    kind: RelKind::ForeignTable,
                    persistence: Persistence::Permanent,
                    columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
                    constraints: Vec::new(),
                    options: Vec::new(),
                    if_not_exists: false,
                    inherits: Vec::new(),
                    extra: pgarbor_catalog::ddl::spec::CreateTableExtra {
                        foreign: Some(ForeignTableSpec { server: server.to_string(), options, columns: Vec::new() }),
                        ..Default::default()
                    },
                };
                Ok(t.create_table(&spec)?.ok_or_else(|| PgError::internal("no table"))?.table)
            };
            ft = make(t, "ft", "fs", vec![opt("filename", &csv_path.display().to_string()), opt("format", "csv")])?;
            ft_empty = make(t, "ft_empty", "fs", vec![opt("filename", &empty_path.display().to_string()), opt("format", "csv")])?;
            ft_prog = make(t, "ft_prog", "fs", vec![opt("program", "echo 1,x"), opt("format", "csv")])?;
            ft_nh = make(t, "ft_nh", "ns", Vec::new())?;
            Ok(())
        })?;
        Ok((dir, env, ft, ft_empty, ft_prog, ft_nh))
    }

    #[test]
    fn analyze_file_fdw_stats_verbose_columns_empty_program_vacuum_and_nohandler() -> Result<()> {
        let (_dir, env, ft, ft_empty, ft_prog, ft_nh) = setup_file_fdw()?;
        let (guc, services, rng) = (NoGuc, NoServices, Cell::new(1u128));
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);

        // ANALYZE ft
        exec_vacuum(&mut cx, &vacuum_cmd(ft, false, None, Vec::new()))?;
        let stats = cx.se.env.snapshot().relation_stats(ft).ok_or_else(|| PgError::internal("missing stats"))?;
        assert_eq!(stats.pages, 1);
        assert_eq!(stats.tuples, 3.0);
        let col_a = stats.column(1, false).ok_or_else(|| PgError::internal("missing col a"))?;
        assert_eq!(col_a.null_frac, 0.0);
        assert_eq!(col_a.distinct, -1.0);
        let col_b = stats.column(2, false).ok_or_else(|| PgError::internal("missing col b"))?;
        assert!((col_b.null_frac - (1.0 / 3.0)).abs() < 1e-5);
        assert!((col_b.distinct - (-2.0 / 3.0)).abs() < 1e-5);

        // ANALYZE VERBOSE ft
        let _ = cx.se.take_notices();
        exec_vacuum(&mut cx, &vacuum_cmd(ft, false, Some("postgres"), Vec::new()))?;
        let notices = cx.se.take_notices();
        assert_eq!(notices.len(), 3);
        assert_eq!(notices[0].severity, Severity::Info);
        assert_eq!(notices[0].message, "analyzing \"public.ft\"");
        assert_eq!(notices[1].message, "\"ft\": file contains 3 rows; 3 rows in sample");
        assert!(notices[2].message.starts_with("finished analyzing table \"postgres.public.ft\"\n"));

        // ANALYZE ft (b): updates b, keeps a, rejects unknown & duplicate columns.
        let err = exec_vacuum(&mut cx, &vacuum_cmd(ft, false, None, vec!["nosuch"]))
            .err().ok_or_else(|| PgError::internal("expected undefined column"))?;
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
        let err = exec_vacuum(&mut cx, &vacuum_cmd(ft, false, None, vec!["a", "a"]))
            .err().ok_or_else(|| PgError::internal("expected duplicate column"))?;
        assert_eq!(err.sqlstate, SqlState::DUPLICATE_COLUMN);
        exec_vacuum(&mut cx, &vacuum_cmd(ft, false, None, vec!["b"]))?;
        let stats = cx.se.env.snapshot().relation_stats(ft).ok_or_else(|| PgError::internal("missing stats"))?;
        assert!(stats.column(1, false).is_some());
        assert!(stats.column(2, false).is_some());

        // Empty CSV: PG 18.7 sets relpages = 1, reltuples = 0, no column stats.
        let _ = cx.se.take_notices();
        exec_vacuum(&mut cx, &vacuum_cmd(ft_empty, false, Some("postgres"), Vec::new()))?;
        let empty_stats = cx.se.env.snapshot().relation_stats(ft_empty).ok_or_else(|| PgError::internal("missing empty stats"))?;
        assert_eq!(empty_stats.pages, 1);
        assert_eq!(empty_stats.tuples, 0.0);
        assert!(empty_stats.column(1, false).is_none());
        let notices = cx.se.take_notices();
        assert_eq!(notices[1].message, "\"ft_empty\": file contains 0 rows; 0 rows in sample");

        // Program option: PG 18.7 warns and leaves stats untouched.
        let _ = cx.se.take_notices();
        exec_vacuum(&mut cx, &vacuum_cmd(ft_prog, false, Some("postgres"), Vec::new()))?;
        assert!(cx.se.env.snapshot().relation_stats(ft_prog).is_none());
        let notices = cx.se.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].severity, Severity::Warning);
        assert_eq!(notices[0].message, "skipping \"ft_prog\" --- cannot analyze this foreign table");

        // VACUUM ANALYZE ft: PG 18.7 warns and skips.
        let _ = cx.se.take_notices();
        exec_vacuum(&mut cx, &vacuum_cmd(ft, true, None, Vec::new()))?;
        let notices = cx.se.take_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].severity, Severity::Warning);
        assert_eq!(notices[0].message, "skipping \"ft\" --- cannot vacuum non-tables or special system tables");

        // Handlerless foreign table: 55000 error.
        let err = exec_vacuum(&mut cx, &vacuum_cmd(ft_nh, false, None, Vec::new()))
            .err().ok_or_else(|| PgError::internal("expected no handler error"))?;
        assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
        assert_eq!(err.message, "foreign-data wrapper \"nohandler\" has no handler");

        // estimate_pages helper: 0 when empty, >= 1 when non-empty.
        let td = tabledesc::foreign_table_desc(&cx.se, ft)?;
        assert_eq!(estimate_pages(&cx.se.env, &td, &[], 0)?, 0);
        let sample_row = vec![Datum::Int4(1), Datum::Text("alpha".to_string())];
        assert_eq!(estimate_pages(&cx.se.env, &td, &[sample_row], 3)?, 1);
        Ok(())
    }
}
