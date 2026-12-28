//! MAINTAIN on the table for CLUSTER and REINDEX TABLE, and USAGE on the language for DO (superuser
//! only for an untrusted language). PostgreSQL 18.6 values: SQLSTATE 42501, `permission denied for
//! table T` (RangeVarCallbackMaintainsTable), `permission denied for language L` (ExecuteDoStmt).

use crate::support;

use pgarbor::Session;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn denied(s: &mut Session, sql: &str) -> String {
    let error = s.simple_query(sql).expect_err(sql);
    assert_eq!(error.sqlstate.code(), "42501", "{sql}");
    error.message.clone()
}

fn count(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    rows(s, sql)
}

#[test]
fn cluster_needs_maintain_on_the_table() {
    let db = pgarbor::Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE clus_role");
    execute(&mut main, "CREATE TABLE clus_t (id int4 PRIMARY KEY, v int4)");
    execute(&mut main, "INSERT INTO clus_t VALUES (1, 30), (2, 10), (3, 20)");
    execute(&mut main, "CREATE INDEX clus_t_v ON clus_t (v)");
    execute(&mut main, "GRANT SELECT, UPDATE ON clus_t TO clus_role");
    execute(&mut main, "SET ROLE clus_role");
    assert_eq!(denied(&mut main, "CLUSTER clus_t USING clus_t_v"), "permission denied for table clus_t");
    execute(&mut main, "RESET ROLE");
    let marked = "SELECT count(*) FROM pg_index WHERE indexrelid = 'clus_t_v'::regclass AND indisclustered";
    assert_eq!(count(&mut main, marked), vec![vec![Datum::Int8(0)]]);
    execute(&mut main, "GRANT MAINTAIN ON clus_t TO clus_role");
    execute(&mut main, "SET ROLE clus_role");
    execute(&mut main, "CLUSTER clus_t USING clus_t_v");
    execute(&mut main, "RESET ROLE");
    assert_eq!(count(&mut main, marked), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn reindex_table_needs_maintain_on_the_table() {
    let db = pgarbor::Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE reidx_role");
    execute(&mut main, "CREATE TABLE reidx_t (id int4 PRIMARY KEY, v int4)");
    execute(&mut main, "INSERT INTO reidx_t VALUES (1, 30), (2, 10), (3, 20)");
    execute(&mut main, "GRANT SELECT, UPDATE ON reidx_t TO reidx_role");
    execute(&mut main, "SET ROLE reidx_role");
    assert_eq!(denied(&mut main, "REINDEX TABLE reidx_t"), "permission denied for table reidx_t");
    assert_eq!(denied(&mut main, "REINDEX INDEX reidx_t_pkey"), "permission denied for index reidx_t_pkey");
    execute(&mut main, "RESET ROLE");
    execute(&mut main, "GRANT MAINTAIN ON reidx_t TO reidx_role");
    execute(&mut main, "SET ROLE reidx_role");
    execute(&mut main, "REINDEX TABLE reidx_t");
    execute(&mut main, "REINDEX INDEX reidx_t_pkey");
    execute(&mut main, "RESET ROLE");
}

#[test]
fn do_in_untrusted_language_needs_superuser() {
    let db = pgarbor::Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE qdo_role");
    execute(
        &mut main,
        "CREATE LANGUAGE qdo_untrusted HANDLER plpgsql_call_handler INLINE plpgsql_inline_handler",
    );
    execute(&mut main, "CREATE TABLE qdo_log (by_role bool)");
    execute(&mut main, "GRANT INSERT ON qdo_log TO qdo_role");
    execute(&mut main, "SET ROLE qdo_role");
    let block = "DO LANGUAGE qdo_untrusted $$ BEGIN INSERT INTO qdo_log VALUES (true); END $$";
    assert_eq!(denied(&mut main, block), "permission denied for language qdo_untrusted");
    // A trusted language needs only USAGE, which PUBLIC holds by default.
    execute(&mut main, "DO LANGUAGE plpgsql $$ BEGIN NULL; END $$");
    execute(&mut main, "RESET ROLE");
    assert_eq!(count(&mut main, "SELECT count(*) FROM qdo_log"), vec![vec![Datum::Int8(0)]]);
    execute(&mut main, block);
    assert_eq!(count(&mut main, "SELECT count(*) FROM qdo_log"), vec![vec![Datum::Int8(1)]]);
}
