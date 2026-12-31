use super::*;

#[test]
fn dump_import_restores_routines_and_triggers() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main", [
        "CREATE TABLE t(a int, b int)",
        "CREATE TABLE log(a int)",
        "CREATE FUNCTION twice(int) RETURNS int LANGUAGE sql IMMUTABLE BEGIN ATOMIC SELECT $1 * 2; END",
        "CREATE FUNCTION bump() RETURNS void LANGUAGE sql BEGIN ATOMIC UPDATE t SET a = 1; UPDATE t SET b = twice(a); END",
        "CREATE TABLE u(a int DEFAULT twice(21), g int GENERATED ALWAYS AS (twice(a)) STORED)",
        "CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (new.a); RETURN new; END $$",
        "CREATE TRIGGER noted AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION note()",
        "INSERT INTO t VALUES (7, 8)",
    ].join(";\n").as_str()));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let dest=c.dir.path().join("imported.pga");
    ok(c.run(&["import",path(&dump),"--db",path(&dest),"--create"]));
    let rows=|sql:&str| json_ok(c.run(&["--json","exec",path(&dest),"-c",sql]))["statements"][0]["rows"].clone();
    assert_eq!(rows("SELECT a FROM log"),json!([[7]]));
    ok(c.run(&["exec",path(&dest),"-c","SELECT bump()"]));
    assert_eq!(rows("SELECT a, b FROM t"),json!([[1,2]]));
    ok(c.run(&["exec",path(&dest),"-c","INSERT INTO u DEFAULT VALUES"]));
    assert_eq!(rows("SELECT a, g FROM u"),json!([[42,84]]));
}

/// Extended statistics, text search objects and column settings survive a round trip, and the
/// second dump equals the first one.
#[test]
fn dump_import_restores_statistics_text_search_and_column_settings() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main", [
        "CREATE SCHEMA s2",
        "CREATE TEXT SEARCH DICTIONARY simp (TEMPLATE = simple, stopwords = english, accept = false)",
        "CREATE TEXT SEARCH DICTIONARY s2.\"Syn\" (TEMPLATE = pg_catalog.simple)",
        "CREATE TEXT SEARCH CONFIGURATION cfg (COPY = english)",
        "ALTER TEXT SEARCH CONFIGURATION cfg ALTER MAPPING FOR asciiword WITH simp, s2.\"Syn\", english_stem",
        "CREATE TABLE t(a int, b int, c text, d tsvector GENERATED ALWAYS AS (to_tsvector('cfg', c)) STORED)",
        "CREATE INDEX ON t USING gin(to_tsvector('cfg', c))",
        "CREATE STATISTICS st (ndistinct) ON a, b FROM t",
        "ALTER STATISTICS st SET STATISTICS 77",
        "CREATE STATISTICS s2.\"St2\" ON (a + 1), b FROM t",
        "ALTER TABLE t ALTER c SET STORAGE EXTERNAL, ALTER c SET COMPRESSION pglz, ALTER a SET STATISTICS 55, ALTER a SET (n_distinct = 5)",
        "INSERT INTO t VALUES (1, 2, 'the Foxes')",
    ].join(";\n").as_str()));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let dest=c.dir.path().join("imported.pga");
    ok(c.run(&["import",path(&dump),"--db",path(&dest),"--create"]));
    let checked=json_ok(c.run(&["--json","exec",path(&dest),"-c",concat!(
        "SELECT stxname::text, stxstattarget::text, stxkind::text FROM pg_statistic_ext ORDER BY 1;\n",
        "SELECT mapdict::regdictionary::text FROM pg_ts_config_map WHERE mapcfg='cfg'::regconfig AND maptokentype=1 ORDER BY mapseqno;\n",
        "SELECT attname::text, attstattarget::text, attstorage::text, attcompression::text, regexp_replace(attoptions::text, 'pg_attver=[0-9]+', 'pg_attver=N') FROM pg_attribute WHERE attrelid='t'::regclass AND attname IN ('a','c') ORDER BY 1"
    )]));
    assert_eq!(checked["statements"][0]["rows"],json!([["St2",null,"{d,f,m,e}"],["st","77","{d}"]]));
    assert_eq!(checked["statements"][1]["rows"],json!([["simp"],["s2.\"Syn\""],["english_stem"]]));
    assert_eq!(checked["statements"][2]["rows"],
        json!([["a","55","p","","{pg_attver=N,n_distinct=5}"],["c",null,"e","p","{pg_attver=N}"]]));
    let again=c.dir.path().join("again.sql");
    ok(c.run(&["dump",path(&dest),"--output",path(&again)]));
    assert_eq!(std::fs::read_to_string(&again).expect("second dump"),std::fs::read_to_string(&dump).expect("first dump"));
}

/// The frame of a PostgreSQL 18 `pg_dump` file, with a table without columns.
#[test]
fn import_reads_the_backslash_commands_of_a_pg_dump_file() {
    let c=Cli::new(); c.init();
    let script="--\n-- PostgreSQL database dump\n--\n\n\\restrict Ayhj\n\n-- Dumped by pg_dump version 18.6\n\nSET statement_timeout = 0;\n\
        CREATE TABLE public.a (x integer);\nCREATE TABLE public.z (\n);\n\n--\n-- Data\n--\n\nCOPY public.a (x) FROM stdin;\n1\n2\n\\.\n\n\n\
        COPY public.z  FROM stdin;\n\n\n\\.\n\n\n--\n-- PostgreSQL database dump complete\n--\n\n\\unrestrict Ayhj\n\n";
    let report=json_ok(c.input(&["--json","import","-","--db",path(&c.db)],script));
    assert_eq!(report["copy_rows"],4);
    assert_eq!(c.rows("main","SELECT (SELECT count(*) FROM a)::int, (SELECT count(*) FROM z)::int"),json!([[2,2]]));
    let refused=c.input(&["import","-","--db",path(&c.db)],"\\restrict k\n\\echo x\nCREATE TABLE late();\n");
    code(&refused,1);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("backslash commands are restricted; only \\unrestrict is allowed"));
    sqlstate(c.sql("main","SELECT FROM late"),"42P01");
}

#[test]
fn dump_copy_blocks_import_the_same_rows() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE TABLE copied(id int, value text, f float8); INSERT INTO copied VALUES (1, E'a\\nb\\t\\\\.', '-0'), (2, NULL, NULL); CREATE TABLE empty(id int)"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--copy","--output",path(&dump)]));
    let text=std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("COPY public.copied (id, value, f) FROM stdin;"));
    assert!(!text.contains("COPY public.empty"));
    let dest=c.dir.path().join("imported.pga");
    ok(c.run(&["import",path(&dump),"--db",path(&dest),"--create"]));
    let report=json_ok(c.run(&["--json","exec",path(&dest),"-c","SELECT id, value, f::text FROM copied ORDER BY id"]));
    assert_eq!(report["statements"][0]["rows"],json!([[1,"a\nb\t\\.","-0"],[2,null,null]]));
}

#[test]
fn dump_import_recreates_types_and_views_in_dependency_order() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE SCHEMA s; CREATE TYPE s.mood AS ENUM ('a','b'); CREATE DOMAIN small AS int CHECK (VALUE < 10); CREATE TYPE pair AS (x s.mood, y small); CREATE TYPE span AS RANGE (subtype = float8); CREATE TABLE t(id int PRIMARY KEY, p pair, r span); INSERT INTO t VALUES (1, '(b,3)', '[1,2)'); CREATE VIEW late AS SELECT 1 AS n; CREATE VIEW early AS SELECT id, p FROM t GROUP BY id; CREATE OR REPLACE VIEW late AS SELECT id AS n FROM early; CREATE MATERIALIZED VIEW kept AS SELECT n FROM late"));
    let dump=c.dir.path().join("dump.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let dest=c.dir.path().join("imported.pga");
    ok(c.run(&["import",path(&dump),"--db",path(&dest),"--create"]));
    let report=json_ok(c.run(&["--json","exec",path(&dest),"-c","SELECT n, p::text, r::text FROM kept, t, late AS l(m)"]));
    assert_eq!(report["statements"][0]["rows"],json!([[1,"(b,3)","[1,2)"]]));
}

/// PostgreSQL's pg_dump writes extended statistics after the relations they describe, so a statistics object
/// on a materialized view restores once the view exists.
#[test]
fn dump_import_restores_statistics_on_a_materialized_view() {
    let c=Cli::new();c.init();
    json_ok(c.sql("main",concat!(
        "CREATE TABLE base(a int, b int); INSERT INTO base VALUES (1, 1), (1, 2);",
        "CREATE MATERIALIZED VIEW mv AS SELECT a, b FROM base WITH DATA;",
        "CREATE STATISTICS mv_stat (ndistinct) ON a, b FROM mv;"
    )));
    let dump=c.dir.path().join("matview_stats.sql");
    ok(c.run(&["dump",path(&c.db),"--output",path(&dump)]));
    let dest=c.dir.path().join("restored.pga");
    ok(c.run(&["import",path(&dump),"--db",path(&dest),"--create","--single-transaction"]));
    let rows=|sql:&str| json_ok(c.run(&["--json","exec",path(&dest),"-c",sql]))["statements"][0]["rows"].clone();
    assert_eq!(rows("SELECT stxname FROM pg_statistic_ext"),json!([["mv_stat"]]));
}

/// A `\.` outside a COPY block is a backslash command like any other, so restricted mode refuses it.
#[test]
fn restricted_mode_refuses_a_stray_copy_terminator() {
    let c=Cli::new(); c.init();
    let refused=c.input(&["import","-","--db",path(&c.db)],"\\restrict k\n\\.\nCREATE TABLE late();\n");
    code(&refused,1);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("backslash commands are restricted; only \\unrestrict is allowed"));
    sqlstate(c.sql("main","SELECT FROM late"),"42P01");
}

/// A data-only dump does not recreate tablespaces, so an unused one does not block it.
#[test]
fn a_data_only_dump_ignores_an_unused_tablespace() {
    let c=Cli::new(); c.init();
    json_ok(c.sql("main","CREATE TABLE d(a int); INSERT INTO d VALUES (7)"));
    // An in-place tablespace needs the setting in the same session as the statement, so a script runs both.
    let script=c.dir.path().join("tablespace.sql");
    std::fs::write(&script,"SET allow_in_place_tablespaces = on;\nCREATE TABLESPACE unused LOCATION '';\n").unwrap();
    ok(c.run(&["import",path(&script),"--db",path(&c.db)]));
    let dump=c.dir.path().join("data.sql");
    ok(c.run(&["dump",path(&c.db),"--data-only","--output",path(&dump)]));
    assert!(std::fs::read_to_string(&dump).unwrap().contains("7"));
}

/// A column privilege is a schema object, so a data-only dump writes the rows and is not blocked by it.
#[test]
fn a_data_only_dump_ignores_a_column_grant() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE g(x int, y int); INSERT INTO g VALUES (1, 2); GRANT SELECT(x) ON g TO PUBLIC"));
    let dump = c.dir.path().join("data.sql");
    ok(c.run(&["dump", path(&c.db), "--data-only", "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("INSERT INTO") && text.contains("(1, 2)"), "{text}");
    assert!(!text.contains("GRANT") && !text.contains("CREATE "), "{text}");
}

/// A data-only dump writes no schema object, so a user-defined operator or collation does not block it.
/// The full dump still refuses them (see `dump_safely_refuses_inheritance_policies_and_extensibility_without_publishing`).
#[test]
fn a_data_only_dump_ignores_schema_objects_that_it_does_not_write() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE d(a int, b int4); INSERT INTO d VALUES (7, 8)"));
    json_ok(c.sql("main", "CREATE OPERATOR === (LEFTARG = int4, RIGHTARG = int4, FUNCTION = int4eq); CREATE COLLATION mycoll FROM \"C\""));
    let dump = c.dir.path().join("data.sql");
    ok(c.run(&["dump", path(&c.db), "--data-only", "--output", path(&dump)]));
    let text = std::fs::read_to_string(&dump).unwrap();
    assert!(text.contains("INSERT INTO public.d (a, b) VALUES (7, 8);"), "{text}");
    assert!(!text.contains("CREATE OPERATOR") && !text.contains("CREATE COLLATION"), "{text}");
}
