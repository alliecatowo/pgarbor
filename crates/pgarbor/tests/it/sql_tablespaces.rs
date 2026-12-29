//! Tablespaces: named catalog objects inside the one file (contracts/amendments/pgarbor-catalog-tablespaces.md).

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

use crate::support::error_pair as error;

use crate::support::db_connect as connect;

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    let show = |row: Vec<Datum>| row[0].as_str().expect("text").to_string();
    rows(s, sql).into_iter().map(show).collect()
}

/// `relation:tablespace` of every relation of `public`, `-` for the default of the database.
fn placed(s: &mut Session) -> Vec<String> {
    text(
        s,
        "SELECT c.relname || ':' || coalesce(t.spcname, '-') FROM pg_class c LEFT JOIN pg_tablespace t ON t.oid = c.reltablespace \
         WHERE c.relnamespace = 'public'::regnamespace ORDER BY c.relname",
    )
}

fn with_spaces(db: &Database) -> Session {
    let mut s = session(db, "main");
    execute(&mut s, "SET allow_in_place_tablespaces = on");
    execute(&mut s, "CREATE TABLESPACE one LOCATION ''");
    execute(&mut s, "CREATE TABLESPACE two LOCATION ''");
    s
}

#[test]
fn a_directory_is_refused_and_leaves_nothing() {
    let (_db, mut s) = crate::support::open_main();
    let (code, message) = error(&mut s, "CREATE TABLESPACE elsewhere LOCATION '/var/data'");
    assert_eq!(code, "58P01", "{message}");
    assert_eq!(error(&mut s, "CREATE TABLESPACE elsewhere LOCATION ''").0, "42P17");
    assert_eq!(text(&mut s, "SELECT spcname::text FROM pg_tablespace ORDER BY oid"), ["pg_default", "pg_global"]);
}

#[test]
fn drop_sees_what_another_database_keeps_there() {
    let db = Database::in_memory().expect("database");
    let mut main = with_spaces(&db);
    execute(&mut main, "CREATE DATABASE other");
    let mut other = connect(&db, "other");
    execute(&mut other, "CREATE TABLE t (a int) TABLESPACE one");
    let refused = ("55000".to_string(), "tablespace \"one\" is not empty".to_string());
    assert_eq!(error(&mut main, "DROP TABLESPACE one"), refused);
    let used = "SELECT d.datname::text FROM pg_database d, pg_tablespace_databases((SELECT oid FROM pg_tablespace WHERE spcname = 'one')) o \
                WHERE d.oid = o";
    assert_eq!(text(&mut main, used), ["other"]);
    execute(&mut other, "ALTER TABLE t SET TABLESPACE two");
    execute(&mut main, "DROP TABLESPACE one");
    assert_eq!(error(&mut other, "CREATE TABLE u (a int) TABLESPACE one").0, "42704");
}

#[test]
fn a_moved_database_keeps_its_relations_in_its_default_tablespace() {
    let db = Database::in_memory().expect("database");
    let mut main = with_spaces(&db);
    execute(&mut main, "CREATE DATABASE app TABLESPACE one");
    let mut app = connect(&db, "app");
    execute(&mut app, "CREATE TABLE home (a int) TABLESPACE one");
    execute(&mut app, "CREATE TABLE away (a int) TABLESPACE two");
    assert_eq!(placed(&mut app), ["away:two", "home:-"]);
    assert_eq!(error(&mut main, "ALTER DATABASE app SET TABLESPACE two").0, "55006");
    drop(app);
    assert_eq!(error(&mut main, "ALTER DATABASE app SET TABLESPACE two").0, "55000");
    execute(&mut main, "ALTER DATABASE app SET TABLESPACE pg_default");
    execute(&mut main, "DROP TABLESPACE one");
    let mut app = connect(&db, "app");
    assert_eq!(placed(&mut app), ["away:two", "home:-"]);
}

#[test]
fn indexes_are_placed_apart_from_their_table() {
    let db = Database::in_memory().expect("database");
    let mut s = with_spaces(&db);
    execute(&mut s, "CREATE TABLE t (a int PRIMARY KEY, b int UNIQUE USING INDEX TABLESPACE two) TABLESPACE one");
    execute(&mut s, "INSERT INTO t SELECT g, g FROM generate_series(1, 50) g");
    assert_eq!(placed(&mut s), ["t:one", "t_b_key:two", "t_pkey:-"]);
    execute(&mut s, "REINDEX (TABLESPACE one, CONCURRENTLY) TABLE t");
    assert_eq!(placed(&mut s), ["t:one", "t_b_key:one", "t_pkey:one"]);
    execute(&mut s, "ALTER INDEX ALL IN TABLESPACE one SET TABLESPACE two");
    assert_eq!(placed(&mut s), ["t:one", "t_b_key:two", "t_pkey:two"]);
    assert_eq!(rows(&mut s, "SELECT a FROM t WHERE b = 7"), vec![vec![Datum::Int4(7)]]);
}

#[test]
fn an_added_key_keeps_its_storage_options() {
    let db = Database::in_memory().expect("database");
    let mut s = with_spaces(&db);
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(
        &mut s,
        "ALTER TABLE t ADD c int UNIQUE WITH (fillfactor = 55), ADD PRIMARY KEY (a) WITH (fillfactor = 60) USING INDEX TABLESPACE one",
    );
    assert_eq!(placed(&mut s), ["t:-", "t_c_key:-", "t_pkey:one"]);
    let options = "SELECT array_to_string(reloptions, ',') FROM pg_class WHERE relkind = 'i' AND relnamespace = 'public'::regnamespace \
                   ORDER BY relname";
    assert_eq!(text(&mut s, options), ["fillfactor=55", "fillfactor=60"]);
}

#[test]
fn clauses_of_schema_elements_are_kept() {
    let db = Database::in_memory().expect("database");
    let mut s = with_spaces(&db);
    execute(&mut s, "CREATE SCHEMA app CREATE TABLE t (a int) TABLESPACE one CREATE INDEX i ON t (a) TABLESPACE two");
    let found = "SELECT relname || ':' || spcname FROM pg_class c JOIN pg_tablespace t ON t.oid = c.reltablespace \
                 WHERE relnamespace = 'app'::regnamespace ORDER BY 1";
    assert_eq!(text(&mut s, found), ["i:two", "t:one"]);
}

/// PostgreSQL finds the tablespace of a relation by its OID: after REINDEX the filenode is new, and the
/// index still lives in the tablespace it was created in.
#[test]
fn filepath_of_a_reindexed_index_stays_in_its_tablespace() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET allow_in_place_tablespaces = on");
    execute(&mut s, "CREATE TABLESPACE fp LOCATION ''");
    execute(&mut s, "CREATE TABLE fp_t(a int); CREATE INDEX fp_i ON fp_t(a) TABLESPACE fp");
    let check = "SELECT (pg_relation_filepath('fp_i') LIKE 'pg_tblspc/' || (SELECT oid FROM pg_tablespace WHERE spcname = 'fp')::text || '/%')::text";
    assert_eq!(text(&mut s, check), vec!["true"]);
    execute(&mut s, "REINDEX INDEX fp_i");
    assert_eq!(text(&mut s, check), vec!["true"]);
}

/// The init fork of an unlogged index is a page of its own tablespace, as its main fork is.
#[test]
fn an_unlogged_index_moves_its_init_fork_with_it() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET allow_in_place_tablespaces = on");
    execute(&mut s, "CREATE TABLESPACE uf LOCATION ''");
    execute(&mut s, "CREATE UNLOGGED TABLE uf_t(a int); CREATE UNIQUE INDEX uf_i ON uf_t(a) TABLESPACE uf");
    assert_eq!(text(&mut s, "SELECT pg_relation_size('uf_i', 'init')::text"), vec!["8192"]);
    assert_eq!(text(&mut s, "SELECT pg_tablespace_size('uf')::text"), vec!["16384"]);
}

/// `public.tablespace` names a table called tablespace: the storage clauses are not read from its name.
#[test]
fn a_qualified_table_named_tablespace_is_created() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE public.tablespace (id integer)");
    assert_eq!(text(&mut s, "SELECT 'tablespace'::regclass::text"), vec!["tablespace"]);
}

/// Shared catalogs keep their indexes in `global/` too, as PostgreSQL 18.6 reports for pg_authid's index.
#[test]
fn shared_catalog_indexes_are_reported_in_global() {
    let (_db, mut s) = crate::support::open_main();
    assert_eq!(text(&mut s, "SELECT (pg_relation_filepath('pg_authid_rolname_index') LIKE 'global/%')::text"), vec!["true"]);
}

/// PG adds up the databases whose files are in pg_default. A database whose default tablespace is elsewhere, and
/// that holds no relation in pg_default, adds nothing to pg_default and is counted in its own tablespace.
#[test]
fn a_database_in_another_default_tablespace_is_counted_in_its_own_tablespace() {
    let db = Database::in_memory().expect("database");
    let mut main = with_spaces(&db);
    let default_before = rows(&mut main, "SELECT pg_tablespace_size('pg_default')")[0][0].clone();
    execute(&mut main, "CREATE DATABASE app TABLESPACE one");
    assert_eq!(rows(&mut main, "SELECT pg_tablespace_size('pg_default')")[0][0], default_before);
    assert_eq!(rows(&mut main, "SELECT pg_tablespace_size('one') > 0 AND pg_tablespace_size('one') = pg_database_size('app')"), [[Datum::Bool(true)]]);
}

/// Relations placed in another database's non-default tablespace are counted in the tablespace that holds them.
#[test]
fn a_database_with_a_relation_in_pg_default_contributes_to_pg_default_size() {
    let db = Database::in_memory().expect("database");
    let mut main = with_spaces(&db);
    let i64_val = |sess: &mut Session, sql: &str| match rows(sess, sql)[0][0] {
        Datum::Int8(n) => n,
        ref d => panic!("expected Int8 for {sql}, got {d:?}"),
    };
    execute(&mut main, "CREATE DATABASE app TABLESPACE one");
    let default_before = i64_val(&mut main, "SELECT pg_tablespace_size('pg_default')");
    let mut app = connect(&db, "app");
    execute(&mut app, "CREATE TABLE away (a int) TABLESPACE pg_default");
    execute(&mut app, "INSERT INTO away SELECT generate_series(1, 500)");
    let away_size = i64_val(&mut app, "SELECT pg_total_relation_size('away')");
    execute(&mut app, "CREATE TABLE placed (b int) TABLESPACE two");
    execute(&mut app, "INSERT INTO placed SELECT generate_series(1, 200)");
    let placed_size = i64_val(&mut app, "SELECT pg_total_relation_size('placed')");
    drop(app);

    assert_eq!(i64_val(&mut main, "SELECT pg_tablespace_size('pg_default')"), default_before + away_size);
    assert_eq!(i64_val(&mut main, "SELECT pg_tablespace_size('two')"), placed_size);
    let total_spaces = i64_val(&mut main, "SELECT pg_tablespace_size('pg_default') + pg_tablespace_size('one') + pg_tablespace_size('two')");
    let total_dbs = i64_val(&mut main, "SELECT sum(pg_database_size(oid))::bigint FROM pg_database");
    assert_eq!(total_spaces, total_dbs);
}
