//! Catalog behaviour of detach, default ACLs, built-in operator classes, persistence and sticky flags.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &str) -> Datum {
    Datum::Text(s.into())
}

#[test]
fn concurrent_detach_keeps_the_bound_as_a_check() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r (a int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (1) TO (10)");
    execute(&mut s, "ALTER TABLE r DETACH PARTITION r1 CONCURRENTLY");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_constraint WHERE conrelid = 'r1'::regclass AND contype = 'c'"),
        vec![vec![Datum::Int8(1)]]
    );
    assert_eq!(rows(&mut s, "SELECT relhassubclass FROM pg_class WHERE relname = 'r'"), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn default_acl_identity_builtin_rename_and_owned_sequences() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO public");
    assert_eq!(
        rows(&mut s, "SELECT (pg_identify_object('pg_default_acl'::regclass, oid, 0)).identity FROM pg_default_acl"),
        vec![vec![text("for role postgres on tables")]]
    );
    execute(&mut s, "ALTER OPERATOR CLASS int4_ops USING btree RENAME TO zz");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_opclass WHERE opcname = 'zz'"),
        vec![vec![Datum::Int8(1)]]
    );
    execute(&mut s, "CREATE TABLE t (a int GENERATED ALWAYS AS IDENTITY)");
    execute(&mut s, "ALTER TABLE t SET UNLOGGED");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_class WHERE relname IN ('t', 't_a_seq') AND relpersistence = 'u'"),
        vec![vec![Datum::Int8(2)]]
    );
}

#[test]
fn settings_naming_missing_objects_are_checked() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "SET default_table_access_method = 'nope'",
        "SET default_tablespace = 'nope'",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET default_table_access_method = 'nope' AS 'SELECT 1'",
    ] {
        assert_eq!(s.simple_query(sql).unwrap_err().sqlstate, pgarbor_common::SqlState::INVALID_PARAMETER_VALUE, "{sql}");
    }
    // Storing the value for later only raises a notice.
    execute(&mut s, "CREATE ROLE r");
    execute(&mut s, "ALTER ROLE r SET default_table_access_method = 'nope'");
}

#[test]
fn exclusion_elements_take_expressions_and_collations() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE x (a text, EXCLUDE USING btree ((lower(a)) WITH =, a COLLATE \"C\" WITH =))");
    execute(&mut s, "INSERT INTO x VALUES ('A')");
    let err = s.simple_query("INSERT INTO x VALUES ('A')").unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::EXCLUSION_VIOLATION);
}

/// The path as the inside of a string literal: a temporary directory may hold an apostrophe.
fn quoted(path: &std::path::Path) -> String {
    path.display().to_string().replace('\'', "''")
}

#[test]
fn large_objects_move_to_and_from_server_files() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let dir = tempfile::tempdir().unwrap();
    let path = quoted(&dir.path().join("it's"));
    execute(&mut s, "SELECT lo_from_bytea(9100, 'abc')");
    execute(&mut s, &format!("SELECT lo_export(9100, '{path}')"));
    execute(&mut s, &format!("SELECT lo_import('{path}', 9101)"));
    assert_eq!(rows(&mut s, "SELECT lo_get(9101) = 'abc'"), vec![vec![Datum::Bool(true)]]);
    let err = s.simple_query("SELECT lo_import('/nonexistent/x')").unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::UNDEFINED_FILE);
}

/// More than one chunk of `lo_import`, ending inside a page.
#[test]
fn large_object_import_streams_long_files() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("long");
    let data: Vec<u8> = (0..200_003u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&file, &data).unwrap();
    execute(&mut s, &format!("SELECT lo_import('{}', 9102)", quoted(&file)));
    assert_eq!(rows(&mut s, "SELECT lo_get(9102)"), vec![vec![Datum::Bytea(data.clone())]]);
    // And back, in as many chunks.
    let copy = dir.path().join("it's a copy");
    execute(&mut s, &format!("SELECT lo_export(9102, '{}')", quoted(&copy)));
    assert_eq!(std::fs::read(&copy).unwrap(), data);
    // A file that cannot be read leaves no object behind.
    assert!(s.simple_query(&format!("SELECT lo_import('{}', 9103)", quoted(dir.path()))).is_err());
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_largeobject_metadata WHERE oid = 9103"), vec![vec![Datum::Int8(0)]]);
}

#[cfg(unix)]
#[test]
fn server_files_never_overwrite_the_database_under_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("x.pga");
    let db = Database::create(&database, Default::default()).unwrap();
    let mut s = session(&db, "main");
    let link = dir.path().join("it's a link");
    std::fs::hard_link(&database, &link).unwrap();
    execute(&mut s, "SELECT lo_from_bytea(9100, 'abc')");
    let length = std::fs::metadata(&database).unwrap().len();
    for sql in [format!("SELECT lo_export(9100, '{}')", quoted(&link)), format!("COPY (SELECT 1) TO '{}'", quoted(&link))] {
        assert_eq!(s.simple_query(&sql).unwrap_err().sqlstate, pgarbor_common::SqlState::OBJECT_IN_USE, "{sql}");
        assert_eq!(std::fs::metadata(&database).unwrap().len(), length);
    }
    // Another file is emptied before it is written.
    let other = dir.path().join("other");
    std::fs::write(&other, "something longer").unwrap();
    execute(&mut s, &format!("SELECT lo_export(9100, '{}')", quoted(&other)));
    assert_eq!(std::fs::read(&other).unwrap(), b"abc");
}

/// PostgreSQL 18.6: the rows of a TOAST table and its index do not change with their table's name or
/// columns; its owner changes both, storage parameters only the table's.
#[test]
fn toast_relations_keep_their_own_versions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE r");
    execute(&mut s, "CREATE TABLE t (a text)");
    let mut versions = |s: &mut _, table: &str| {
        let toast = format!("(SELECT reltoastrelid FROM pg_class WHERE oid = '{table}'::regclass)");
        rows(s, &format!("SELECT xmin::text FROM pg_class WHERE oid = {toast} UNION ALL \
            SELECT c.xmin::text FROM pg_class c, pg_index i WHERE c.oid = i.indexrelid AND i.indrelid = {toast}"))
    };
    let created = versions(&mut s, "t");
    assert_eq!(created.len(), 2);
    execute(&mut s, "ALTER TABLE t RENAME TO u");
    execute(&mut s, "ALTER TABLE u ADD COLUMN b int");
    assert_eq!(versions(&mut s, "u"), created);
    execute(&mut s, "ALTER TABLE u SET (fillfactor = 70)");
    let set = versions(&mut s, "u");
    assert_ne!(set[0], created[0]);
    assert_eq!(set[1], created[1]);
    execute(&mut s, "ALTER TABLE u OWNER TO r");
    let owned = versions(&mut s, "u");
    assert_ne!(owned[0], set[0]);
    assert_ne!(owned[1], set[1]);
}

/// PostgreSQL 18.6 reports 6 for a changed type beside a volatile default.
#[test]
fn a_rewrite_reports_all_its_reasons() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int)");
    execute(&mut s, "CREATE FUNCTION r() RETURNS event_trigger LANGUAGE plpgsql AS \
        $$ BEGIN RAISE NOTICE 'reason %', pg_event_trigger_table_rewrite_reason(); END $$");
    execute(&mut s, "CREATE EVENT TRIGGER e ON table_rewrite EXECUTE FUNCTION r()");
    for sql in [
        "ALTER TABLE t ALTER id TYPE bigint, ADD x float8 DEFAULT random()",
        "ALTER TABLE t ALTER id TYPE int, ADD y int GENERATED ALWAYS AS (1) STORED",
    ] {
        let results = s.simple_query(sql).unwrap();
        let notices: Vec<&str> = results.iter().flat_map(|r| &r.notices).map(|n| n.message.as_str()).collect();
        assert_eq!(notices, ["reason 6"], "{sql}");
    }
}

/// PostgreSQL 18.6 marks only `int4_dist(integer, integer)`.
#[test]
fn extension_update_alters_the_signatures_its_script_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE EXTENSION btree_gist VERSION '1.5'");
    execute(&mut s, "CREATE FUNCTION int4_dist(text, text) RETURNS int LANGUAGE sql AS 'SELECT 1'");
    execute(&mut s, "ALTER EXTENSION btree_gist ADD FUNCTION int4_dist(text, text)");
    execute(&mut s, "ALTER EXTENSION btree_gist UPDATE TO '1.6'");
    assert_eq!(
        rows(&mut s, "SELECT proparallel::text FROM pg_proc WHERE proname = 'int4_dist' ORDER BY pronargs, proargtypes[0]::regtype::text"),
        vec![vec![text("s")], vec![text("u")]]
    );
}

/// PostgreSQL 18.6: "collations are not supported by type boolean".
#[test]
fn an_inference_predicate_keeps_its_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id int, active bool)");
    execute(&mut s, "CREATE UNIQUE INDEX ON t (id) WHERE active");
    for predicate in ["active COLLATE \"C\"", "(active COLLATE \"C\")"] {
        let sql = format!("INSERT INTO t VALUES (1, true) ON CONFLICT (id) WHERE {predicate} DO NOTHING");
        let err = s.simple_query(&sql).unwrap_err();
        assert_eq!((err.sqlstate, err.message.as_str()), (pgarbor_common::SqlState::DATATYPE_MISMATCH, "collations are not supported by type boolean"), "{sql}");
    }
}

/// PostgreSQL 18.6: "function int4_dist(integer, integer) does not exist".
#[test]
fn extension_update_fails_for_a_renamed_script_function() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE EXTENSION btree_gist VERSION '1.5'");
    execute(&mut s, "ALTER FUNCTION int4_dist(integer, integer) RENAME TO mine");
    let err = s.simple_query("ALTER EXTENSION btree_gist UPDATE TO '1.6'").unwrap_err();
    assert_eq!(
        (err.sqlstate, err.message.as_str()),
        (pgarbor_common::SqlState::UNDEFINED_FUNCTION, "function int4_dist(integer, integer) does not exist")
    );
    assert_eq!(rows(&mut s, "SELECT extversion FROM pg_extension WHERE extname = 'btree_gist'"), vec![vec![text("1.5")]]);
}

/// PostgreSQL 18.6: the `pg_inherits` row of a parent that stays is not written again.
#[test]
fn each_inheritance_parent_keeps_its_own_row_version() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["CREATE TABLE p1 (a int)", "CREATE TABLE p2 (b int)", "CREATE TABLE ch () INHERITS (p1, p2)"] {
        execute(&mut s, sql);
    }
    let first = "SELECT xmin::text FROM pg_inherits WHERE inhparent = 'p1'::regclass";
    let before = rows(&mut s, first);
    execute(&mut s, "ALTER TABLE ch NO INHERIT p2");
    assert_eq!(rows(&mut s, first), before);
    execute(&mut s, "ALTER TABLE ch INHERIT p2");
    assert_eq!(rows(&mut s, first), before);
    let second = "SELECT xmin::text FROM pg_inherits WHERE inhparent = 'p2'::regclass";
    assert_ne!(rows(&mut s, second), before);
}

/// PostgreSQL 18.6: a later grant to another role adds a `pg_shdepend` row and leaves the first.
#[test]
fn each_shared_dependency_keeps_its_own_row_version() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["CREATE ROLE a", "CREATE ROLE b", "CREATE TABLE g (i int)"] {
        execute(&mut s, sql);
    }
    for object in ["SCHEMA pg_catalog", "TABLE g"] {
        let privilege = if object == "TABLE g" { "SELECT" } else { "CREATE" };
        let version = |role: &str| format!("SELECT xmin::text FROM pg_shdepend WHERE refobjid = '{role}'::regrole AND deptype = 'a' ORDER BY objid DESC LIMIT 1");
        execute(&mut s, &format!("GRANT {privilege} ON {object} TO a"));
        let a = rows(&mut s, &version("a"));
        execute(&mut s, &format!("GRANT {privilege} ON {object} TO b"));
        assert_eq!(rows(&mut s, &version("a")), a, "{object}");
        assert_ne!(rows(&mut s, &version("b")), a, "{object}");
    }
    // A new owner rewrites the owner's row only.
    let kept = "SELECT xmin::text FROM pg_shdepend WHERE objid = 'g'::regclass AND refobjid = 'a'::regrole";
    let before = rows(&mut s, kept);
    execute(&mut s, "ALTER TABLE g OWNER TO b");
    assert_eq!(rows(&mut s, kept), before);
    let owner = "SELECT xmin::text FROM pg_shdepend WHERE objid = 'g'::regclass AND deptype = 'o'";
    assert_ne!(rows(&mut s, owner), before);
}

/// PostgreSQL 18.6: a bare `NULLS` is an operator class name, or a syntax error after one.
#[test]
fn an_inference_element_takes_nulls_only_with_first_or_last() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE c (id int PRIMARY KEY)");
    for element in ["id int4_ops NULLS", "id ASC NULLS", "id int4_ops nulls x"] {
        let sql = format!("INSERT INTO c VALUES (1) ON CONFLICT ({element}) DO NOTHING");
        let err = s.simple_query(&sql).unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR, "{sql}");
        assert_eq!(err.message.to_lowercase(), "syntax error at or near \"nulls\"", "{sql}");
    }
    let err = s.simple_query("INSERT INTO c VALUES (1) ON CONFLICT (id nulls) DO NOTHING").unwrap_err();
    assert_eq!(err.message, "operator class \"nulls\" does not exist for access method \"btree\"");
}

/// PostgreSQL 18.6 leaves the chunks of the second row where they are. Their places are not known here.
#[test]
fn toast_ctids_are_refused_once_rows_were_removed() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tt (id int, v text)");
    execute(&mut s, "ALTER TABLE tt ALTER v SET STORAGE EXTERNAL");
    execute(&mut s, "INSERT INTO tt VALUES (1, repeat('x', 3000)), (2, repeat('y', 3000))");
    let toast = match &rows(&mut s, "SELECT reltoastrelid::regclass::text FROM pg_class WHERE oid = 'tt'::regclass")[0][0] {
        Datum::Text(name) => name.to_string(),
        other => panic!("{other:?}"),
    };
    let places = format!("SELECT ctid::text FROM {toast}");
    assert_eq!(rows(&mut s, &places), [["(0,1)"], ["(0,2)"], ["(0,3)"], ["(0,4)"]].map(|r| vec![text(r[0])]));
    execute(&mut s, "DELETE FROM tt WHERE id = 1");
    assert_eq!(s.simple_query(&places).unwrap_err().sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(rows(&mut s, &format!("SELECT count(*) FROM {toast}")), vec![vec![Datum::Int8(2)]]);
}

/// PostgreSQL 18.6: only an update that carries the stored value over keeps its chunk id.
#[test]
fn a_recomputed_long_value_gets_a_new_chunk_id() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE tt (id int PRIMARY KEY, v text)");
    execute(&mut s, "ALTER TABLE tt ALTER v SET STORAGE EXTERNAL");
    execute(&mut s, "INSERT INTO tt VALUES (1, repeat('x', 5000))");
    let id = "SELECT pg_column_toast_chunk_id(v)::text FROM tt";
    let mut held = rows(&mut s, id);
    for value in ["v", "coalesce(v, 'a')", "CASE WHEN id = 1 THEN v END", "v::text", "(SELECT v FROM tt t2 WHERE t2.id = tt.id)"] {
        execute(&mut s, &format!("UPDATE tt SET v = {value}"));
        assert_eq!(rows(&mut s, id), held, "{value}");
    }
    for sql in [
        "UPDATE tt SET v = v || ''",
        "INSERT INTO tt VALUES (1, 'a') ON CONFLICT (id) DO UPDATE SET v = tt.v || ''",
    ] {
        execute(&mut s, sql);
        let now = rows(&mut s, id);
        assert_ne!(now, held, "{sql}");
        held = now;
    }
    execute(&mut s, "INSERT INTO tt VALUES (1, 'a') ON CONFLICT (id) DO UPDATE SET v = tt.v");
    assert_eq!(rows(&mut s, id), held);
}

/// PostgreSQL 18.7 adds this pg_upgrade function, parallel unsafe like its siblings that write.
#[test]
fn the_attribute_versions_function_is_unsafe_and_described() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    assert_eq!(
        rows(&mut s, "SELECT proparallel::text, obj_description(oid, 'pg_proc') FROM pg_proc WHERE proname = 'binary_upgrade_set_next_attribute_versions'"),
        vec![vec![text("u"), text("for use by pg_upgrade (per-attribute versions)")]]
    );
}
