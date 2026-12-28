//! FOREIGN DATA WRAPPER, SERVER and USER MAPPING as catalog objects. Expected values were read from
//! PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

fn failure(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn cell(value: &Datum) -> String {
    match value {
        Datum::Null => "NULL".to_string(),
        Datum::Bool(b) => if *b { "t" } else { "f" }.to_string(),
        Datum::Int2(n) => n.to_string(),
        Datum::Int4(n) => n.to_string(),
        Datum::Int8(n) => n.to_string(),
        Datum::Oid(n) => n.to_string(),
        Datum::Float4(n) => n.to_string(),
        Datum::Char(0) => String::new(),
        Datum::Char(c) => char::from(*c).to_string(),
        other => other.as_str().unwrap_or_else(|| panic!("cast to text in the query: {other:?}")).to_string(),
    }
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(cell).collect::<Vec<_>>().join("|"))
            .collect(),
        other => panic!("expected rows: {other:?}"),
    }
}

fn expect(s: &mut Session, sql: &str, code: &str, message: &str) {
    assert_eq!(failure(s, sql), (code.to_string(), message.to_string()), "{sql}");
}

#[test]
fn options_are_added_set_and_dropped() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE FOREIGN DATA WRAPPER w1 OPTIONS (a '1', user 'u')");
    run(&mut s, "ALTER FOREIGN DATA WRAPPER w1 OPTIONS (SET a '9', DROP user, ADD b '2', set 'x', \"sel ect\" '')");
    assert_eq!(rows(&mut s, "SELECT fdwoptions::text FROM pg_foreign_data_wrapper"), [r#"{a=9,b=2,set=x,"sel ect="}"#]);
    expect(&mut s, "ALTER FOREIGN DATA WRAPPER w1 OPTIONS (SET zz '1')", "42704", "option \"zz\" not found");
    expect(&mut s, "ALTER FOREIGN DATA WRAPPER w1 OPTIONS (a '1')", "42710", "option \"a\" provided more than once");
    expect(&mut s, "ALTER FOREIGN DATA WRAPPER w1", "42601", "syntax error at end of input");
    expect(&mut s, "CREATE FOREIGN DATA WRAPPER w1", "42710", "foreign-data wrapper \"w1\" already exists");
    expect(&mut s, "CREATE FOREIGN DATA WRAPPER w2 HANDLER nosuch", "42883", "function nosuch() does not exist");
    expect(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER w2 HANDLER pg_backend_pid",
        "42809",
        "function pg_backend_pid must return type fdw_handler",
    );
    // `mapping` stays usable as a role name.
    run(&mut s, "CREATE USER mapping; DROP USER mapping");
}

#[test]
fn servers_and_mappings_hang_off_their_wrapper() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER w1 VALIDATOR postgresql_fdw_validator;
         CREATE SERVER s1 TYPE 't' VERSION 'v1' FOREIGN DATA WRAPPER w1 OPTIONS (host 'h');
         ALTER SERVER s1 VERSION NULL;
         CREATE USER MAPPING FOR public SERVER s1 OPTIONS (user 'u', password 'p');
         ALTER USER MAPPING FOR public SERVER s1 OPTIONS (DROP password);
         CREATE SERVER IF NOT EXISTS s1 FOREIGN DATA WRAPPER nosuch;
         DROP USER MAPPING IF EXISTS FOR nosuch SERVER s1",
    );
    expect(&mut s, "CREATE SERVER s2 FOREIGN DATA WRAPPER w1 OPTIONS (hst 'h')", "42601", "invalid option \"hst\"");
    expect(
        &mut s,
        "CREATE USER MAPPING FOR public SERVER s1",
        "42710",
        "user mapping for \"public\" already exists for server \"s1\"",
    );
    assert_eq!(rows(&mut s, "SELECT srvname, srvtype, srvversion, srvoptions::text FROM pg_foreign_server"), ["s1|t|NULL|{host=h}"]);
    assert_eq!(rows(&mut s, "SELECT srvname, usename, umoptions::text FROM pg_user_mappings"), ["s1|public|{user=u}"]);
    assert_eq!(
        rows(&mut s, "SELECT authorization_identifier, option_name, option_value FROM information_schema.user_mapping_options"),
        ["PUBLIC|user|u"]
    );
    let e = s.simple_query("DROP FOREIGN DATA WRAPPER w1").err().expect("dependents");
    assert_eq!(e.sqlstate.code(), "2BP01");
    assert_eq!(
        e.detail.as_deref(),
        Some("server s1 depends on foreign-data wrapper w1\nuser mapping for public on server s1 depends on server s1")
    );
    run(&mut s, "BEGIN; DROP FOREIGN DATA WRAPPER w1 CASCADE; ROLLBACK");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_user_mapping"), ["1"]);
    run(&mut s, "DROP FOREIGN DATA WRAPPER w1 CASCADE");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_foreign_server"), ["0"]);
}

#[test]
fn a_user_validator_runs_before_the_row_is_stored() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE TABLE calls (n serial, line text);
         CREATE FUNCTION uval(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO calls (line) VALUES ($1::text || ' ' || $2::regclass::text || ' ' || (SELECT count(*) FROM pg_foreign_server));
           IF $1 @> ARRAY['bad=1'] THEN RAISE EXCEPTION 'bad opt'; END IF;
         END $$;
         CREATE FOREIGN DATA WRAPPER uw VALIDATOR uval;
         CREATE SERVER us FOREIGN DATA WRAPPER uw OPTIONS (good '1');
         ALTER SERVER us VERSION '2';
         CREATE USER MAPPING FOR public SERVER us",
    );
    assert_eq!(
        rows(&mut s, "SELECT line FROM calls ORDER BY n"),
        ["{} pg_foreign_data_wrapper 0", "{good=1} pg_foreign_server 0", "{} pg_user_mapping 1"]
    );
    expect(&mut s, "ALTER SERVER us OPTIONS (bad '1')", "P0001", "bad opt");
    assert_eq!(rows(&mut s, "SELECT srvoptions::text FROM pg_foreign_server"), ["{good=1}"]);
    assert_eq!(failure(&mut s, "DROP FUNCTION uval(text[], oid)").0, "2BP01");
}

#[test]
fn altering_table_options_validates_only_the_lists_it_changes() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE TABLE calls (n serial, line text);
         CREATE FUNCTION uval(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO calls (line) VALUES ($1::text || ' ' || $2::regclass::text);
         END $$;
         CREATE FOREIGN DATA WRAPPER uw;
         CREATE SERVER us FOREIGN DATA WRAPPER uw;
         CREATE FOREIGN TABLE t (a int OPTIONS (x '1'), b int OPTIONS (y '2')) SERVER us OPTIONS (tb '1');
         ALTER FOREIGN DATA WRAPPER uw VALIDATOR uval;
         ALTER FOREIGN TABLE t ALTER COLUMN a OPTIONS (DROP x);
         ALTER FOREIGN TABLE t OPTIONS (DROP tb);
         ALTER FOREIGN TABLE t ALTER COLUMN b OPTIONS (ADD z '1'), OPTIONS (ADD q '1'), ALTER COLUMN b OPTIONS (DROP z)",
    );
    assert_eq!(
        rows(&mut s, "SELECT line FROM calls ORDER BY n"),
        [
            "{} pg_attribute",
            "{} pg_foreign_table",
            "{y=2,z=1} pg_attribute",
            "{q=1} pg_foreign_table",
            "{y=2} pg_attribute",
        ]
    );
}

#[test]
fn owners_and_usage_decide_who_may_change_what() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ROLE a;
         CREATE FOREIGN DATA WRAPPER w1 OPTIONS (o '1');
         CREATE SERVER s1 FOREIGN DATA WRAPPER w1;
         CREATE USER MAPPING FOR postgres SERVER s1 OPTIONS (password 'p');
         SET ROLE a",
    );
    expect(&mut s, "CREATE FOREIGN DATA WRAPPER wx", "42501", "permission denied to create foreign-data wrapper \"wx\"");
    expect(&mut s, "ALTER FOREIGN DATA WRAPPER w1 RENAME TO w9", "42501", "must be owner of foreign-data wrapper w1");
    expect(&mut s, "CREATE SERVER sx FOREIGN DATA WRAPPER w1", "42501", "permission denied for foreign-data wrapper w1");
    expect(&mut s, "ALTER SERVER s1 VERSION '1'", "42501", "must be owner of foreign server s1");
    expect(&mut s, "CREATE USER MAPPING FOR a SERVER s1", "42501", "permission denied for foreign server s1");
    assert_eq!(rows(&mut s, "SELECT usename, umoptions::text FROM pg_user_mappings"), ["postgres|NULL"]);
    assert!(rows(&mut s, "SELECT * FROM information_schema.foreign_servers").is_empty());
    run(&mut s, "RESET ROLE");
    expect(&mut s, "GRANT SELECT ON FOREIGN SERVER s1 TO a", "0LP01", "invalid privilege type SELECT for foreign server");
    expect(
        &mut s,
        "ALTER FOREIGN DATA WRAPPER w1 OWNER TO a",
        "42501",
        "permission denied to change owner of foreign-data wrapper \"w1\"",
    );
    run(
        &mut s,
        "GRANT USAGE ON FOREIGN DATA WRAPPER w1 TO a;
         GRANT USAGE ON FOREIGN SERVER s1 TO a WITH GRANT OPTION;
         SET ROLE a;
         CREATE SERVER sx FOREIGN DATA WRAPPER w1;
         CREATE USER MAPPING FOR a SERVER s1",
    );
    expect(&mut s, "DROP USER MAPPING FOR postgres SERVER s1", "42501", "must be owner of foreign server s1");
    run(&mut s, "RESET ROLE; ALTER SERVER s1 OWNER TO a");
    assert_eq!(rows(&mut s, "SELECT srvacl::text FROM pg_foreign_server WHERE srvname = 's1'"), ["{a=U*/a}"]);
    assert_eq!(
        rows(&mut s, "SELECT has_server_privilege('a', 's1', 'USAGE'), has_foreign_data_wrapper_privilege('a', 'w1', 'USAGE')"),
        ["t|t"]
    );
    let e = s.simple_query("DROP ROLE a").err().expect("role in use");
    let detail = e.detail.clone().unwrap_or_default();
    for line in ["privileges for foreign-data wrapper w1", "owner of server sx", "owner of user mapping for a on server s1"] {
        assert!(detail.lines().any(|l| l == line), "{line} in {detail}");
    }
}

#[test]
fn a_foreign_table_without_a_handler_exists_but_cannot_be_read() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER fw;
         CREATE SERVER fs FOREIGN DATA WRAPPER fw;
         CREATE FOREIGN TABLE ft (a int OPTIONS (c 'x', user 'y') NOT NULL, b text DEFAULT 'z', CHECK (a > 0))
           SERVER fs OPTIONS (t 'y');
         CREATE FOREIGN TABLE IF NOT EXISTS ft (a int) SERVER fs;
         CREATE VIEW fv AS SELECT a FROM ft;
         PREPARE p AS SELECT * FROM ft",
    );
    for sql in [
        "SELECT * FROM ft",
        "SELECT * FROM fv",
        "SELECT * FROM ft WHERE false",
        "EXPLAIN SELECT * FROM ft",
        "EXECUTE p",
        "INSERT INTO ft VALUES (1)",
        "UPDATE ft SET a = 1",
        "DELETE FROM ft",
        "TRUNCATE ft",
        "ANALYZE ft",
    ] {
        expect(&mut s, sql, "55000", "foreign-data wrapper \"fw\" has no handler");
    }
    assert_eq!(
        rows(&mut s, "SELECT relkind, relfilenode, relam, reltuples, relreplident FROM pg_class WHERE relname = 'ft'"),
        ["f|0|0|-1|n"]
    );
    assert_eq!(
        rows(&mut s, "SELECT attname, attnotnull, attfdwoptions::text FROM pg_attribute WHERE attrelid = 'ft'::regclass AND attnum > 0"),
        ["a|t|{c=x,user=y}", "b|f|NULL"]
    );
    run(
        &mut s,
        "ALTER FOREIGN TABLE ft OPTIONS (SET t 'q', u 'v');
         ALTER FOREIGN TABLE ft ALTER COLUMN a OPTIONS (DROP c, DROP user, d 'w');
         ALTER FOREIGN TABLE ft ADD COLUMN c int;
         ALTER FOREIGN TABLE ft RENAME TO ft9",
    );
    assert_eq!(rows(&mut s, "SELECT ftoptions::text FROM pg_foreign_table"), ["{t=q,u=v}"]);
    assert_eq!(
        rows(&mut s, "SELECT table_name, column_name, option_name, option_value FROM information_schema.column_options"),
        ["ft9|a|d|w"]
    );
    assert_eq!(
        rows(&mut s, "SELECT foreign_table_name, foreign_server_name FROM information_schema.foreign_tables"),
        ["ft9|fs"]
    );
    let e = s.simple_query("DROP SERVER fs").err().expect("dependents");
    assert_eq!(e.detail.as_deref(), Some("foreign table ft9 depends on server fs\nview fv depends on foreign table ft9"));
    let e = s.simple_query("DROP TABLE ft9").err().expect("wrong kind");
    assert_eq!((e.message.as_str(), e.hint.as_deref()), ("\"ft9\" is not a table", Some("Use DROP FOREIGN TABLE to remove a foreign table.")));
    run(&mut s, "DROP FOREIGN TABLE ft9 CASCADE; DROP FOREIGN TABLE IF EXISTS ft9; DROP SERVER fs");
}

#[test]
fn foreign_tables_take_part_in_hierarchies_and_refuse_keys() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER fw;
         CREATE SERVER fs FOREIGN DATA WRAPPER fw;
         CREATE TABLE src (a int PRIMARY KEY, b text DEFAULT 'q', c int GENERATED ALWAYS AS IDENTITY);
         CREATE FOREIGN TABLE f1 (LIKE src INCLUDING ALL) SERVER fs;
         CREATE TABLE par (a int) PARTITION BY LIST (a);
         CREATE TABLE plain (a int)",
    );
    assert_eq!(
        rows(&mut s, "SELECT attname, attnotnull, attidentity FROM pg_attribute WHERE attrelid = 'f1'::regclass AND attnum > 0"),
        ["a|t|", "b|f|", "c|t|"]
    );
    assert_eq!(rows(&mut s, "SELECT count(*) FROM par"), ["0"]);
    run(&mut s, "CREATE FOREIGN TABLE fp PARTITION OF par FOR VALUES IN (1) SERVER fs OPTIONS (x 'y')");
    for sql in ["SELECT * FROM par", "INSERT INTO par VALUES (1)"] {
        expect(&mut s, sql, "55000", "foreign-data wrapper \"fw\" has no handler");
    }
    for (sql, kind, position) in [
        ("CREATE FOREIGN TABLE t (a int PRIMARY KEY) SERVER fs", "primary key", 31),
        ("CREATE FOREIGN TABLE t (a int CONSTRAINT zz UNIQUE) SERVER fs", "unique", 31),
        ("CREATE FOREIGN TABLE t (a int REFERENCES src) SERVER fs", "foreign key", 31),
        ("CREATE FOREIGN TABLE t (a int, EXCLUDE (a WITH =)) SERVER fs", "exclusion", 32),
    ] {
        let e = s.simple_query(sql).err().expect(sql);
        assert_eq!(e.sqlstate.code(), "0A000", "{sql}");
        assert_eq!(e.message, format!("{kind} constraints are not supported on foreign tables"));
        assert_eq!(e.position, Some(position), "{sql}");
    }
    expect(&mut s, "CREATE FOREIGN TABLE t (a int) SERVER nosuch", "42704", "server \"nosuch\" does not exist");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_class WHERE relname = 't'"), ["0"]);
    expect(&mut s, "CREATE FOREIGN TABLE t (a int) WITH (fillfactor = 50) SERVER fs", "42601", "syntax error at or near \"WITH\"");
    expect(&mut s, "CREATE FOREIGN TABLE t (a int)", "42601", "syntax error at end of input");
    expect(&mut s, "ALTER FOREIGN TABLE plain ADD COLUMN c int", "42809", "\"plain\" is not a foreign table");
    expect(&mut s, "ALTER TABLE plain OPTIONS (a 'b')", "42809", "ALTER action OPTIONS cannot be performed on relation \"plain\"");
    expect(&mut s, "DROP FOREIGN TABLE plain", "42809", "\"plain\" is not a foreign table");
}

#[test]
fn table_names_that_read_like_clauses() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE FOREIGN DATA WRAPPER w; CREATE SERVER server FOREIGN DATA WRAPPER w");
    run(&mut s, "CREATE FOREIGN TABLE public.server (id int) SERVER server");
    run(&mut s, "DROP FOREIGN TABLE server");
    run(&mut s, "CREATE FOREIGN TABLE IF NOT EXISTS inherits (id int OPTIONS (a 'b')) SERVER server");
    run(&mut s, "CREATE TABLE server (id int) PARTITION BY LIST (id)");
    run(&mut s, "CREATE FOREIGN TABLE p1 PARTITION OF public.server DEFAULT SERVER server");
    assert_eq!(
        rows(&mut s, "SELECT attfdwoptions::text FROM pg_attribute WHERE attrelid = 'inherits'::regclass AND attname = 'id'"),
        ["{a=b}"]
    );
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_foreign_table"), ["2"]);
}

#[test]
fn a_function_named_options_is_not_an_options_action() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE FUNCTION options(int) RETURNS int LANGUAGE sql AS 'select $1'");
    run(&mut s, "CREATE TABLE t (c int, d int)");
    run(&mut s, "ALTER TABLE t ALTER COLUMN c SET DEFAULT options(1)");
    run(&mut s, "ALTER TABLE IF EXISTS ONLY t ALTER d SET DEFAULT 1 + options(2)");
    run(&mut s, "INSERT INTO t DEFAULT VALUES");
    run(&mut s, "ALTER TABLE t ALTER c TYPE int USING options(c)");
    assert_eq!(rows(&mut s, "SELECT c, d FROM t"), ["1|3"]);
    for (sql, action) in [
        ("ALTER TABLE t OPTIONS (a 'b')", "OPTIONS"),
        ("ALTER TABLE public.t * ALTER COLUMN c OPTIONS (a 'b')", "ALTER COLUMN ... OPTIONS"),
    ] {
        expect(&mut s, sql, "42809", &format!("ALTER action {action} cannot be performed on relation \"t\""));
    }
}

#[test]
fn drop_owned_revokes_grants_on_objects_it_does_not_drop() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE ROLE g;
         CREATE FOREIGN DATA WRAPPER w;
         CREATE SERVER s FOREIGN DATA WRAPPER w;
         GRANT USAGE ON FOREIGN DATA WRAPPER w TO g;
         GRANT USAGE ON FOREIGN SERVER s TO g;
         CREATE TRUSTED LANGUAGE l HANDLER plpgsql_call_handler;
         GRANT USAGE ON LANGUAGE l TO g;
         DROP OWNED BY g",
    );
    let left = "SELECT (SELECT count(*) FROM aclexplode((SELECT fdwacl FROM pg_foreign_data_wrapper)) WHERE grantee = 'g'::regrole) \
                + (SELECT count(*) FROM aclexplode((SELECT srvacl FROM pg_foreign_server)) WHERE grantee = 'g'::regrole)";
    assert_eq!(rows(&mut s, left), ["0"]);
    // The role can go only once no ACL names it, the one of the language included.
    run(&mut s, "DROP ROLE g");
}

#[test]
fn a_validator_rejects_an_action_before_a_later_one_is_applied() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FUNCTION uval(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ BEGIN
           IF $1 @> ARRAY['bad=1'] THEN RAISE EXCEPTION 'bad opt'; END IF;
         END $$;
         CREATE FOREIGN DATA WRAPPER uw;
         CREATE SERVER us FOREIGN DATA WRAPPER uw;
         CREATE FOREIGN TABLE t (a int) SERVER us;
         ALTER FOREIGN DATA WRAPPER uw VALIDATOR uval",
    );
    expect(&mut s, "ALTER FOREIGN TABLE t OPTIONS (ADD bad '1'), ALTER a OPTIONS (DROP nosuch)", "P0001", "bad opt");
    expect(&mut s, "ALTER FOREIGN TABLE t OPTIONS (ADD bad '1'), ALTER nocol OPTIONS (ADD y '1')", "P0001", "bad opt");
    expect(&mut s, "ALTER FOREIGN TABLE t OPTIONS (ADD x '1'), ALTER a OPTIONS (DROP nosuch)", "42704", "option \"nosuch\" not found");
    expect(&mut s, "ALTER FOREIGN TABLE t ALTER a OPTIONS (DROP nosuch), OPTIONS (ADD bad '1')", "42704", "option \"nosuch\" not found");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_foreign_table WHERE ftoptions IS NULL"), ["1"]);
}

/// A validator may run statements of its own. What is stored is the option list it accepted, on the
/// object as it was looked up, or nothing if the validator changed that object. Results from PostgreSQL
/// 18.6.
#[test]
fn a_validator_that_changes_the_object_stops_the_statement() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FUNCTION uval(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ DECLARE stmt text; BEGIN
           IF $1 @> ARRAY['a=1', 'b=1'] THEN RAISE EXCEPTION 'a and b'; END IF;
           FOREACH stmt IN ARRAY $1 LOOP
             IF stmt LIKE 'run=%' THEN EXECUTE substr(stmt, 5); END IF;
             IF stmt = 'a=1' THEN ALTER SERVER us OPTIONS (ADD b '1'); END IF;
           END LOOP;
         END $$;
         CREATE FOREIGN DATA WRAPPER uw VALIDATOR uval;
         CREATE SERVER us VERSION '3' FOREIGN DATA WRAPPER uw;
         CREATE USER MAPPING FOR public SERVER us",
    );
    let changed = "attempted to update invisible tuple";
    expect(&mut s, "ALTER SERVER us OPTIONS (ADD a '1')", "55000", changed);
    // A write counts even when it stores what was there.
    for nested in [
        "ALTER SERVER us VERSION ''3''",
        "ALTER SERVER us RENAME TO us2",
        "GRANT USAGE ON FOREIGN SERVER us TO pg_monitor",
        "DROP SERVER us CASCADE",
    ] {
        expect(&mut s, &format!("ALTER SERVER us OPTIONS (ADD run '{nested}')"), "55000", changed);
    }
    let mapping = "ALTER USER MAPPING FOR public SERVER us OPTIONS";
    expect(&mut s, &format!("{mapping} (ADD run 'ALTER USER MAPPING FOR public SERVER us OPTIONS (ADD x ''1'')')"), "55000", changed);
    expect(&mut s, &format!("{mapping} (ADD run 'DROP USER MAPPING FOR public SERVER us')"), "55000", changed);
    let wrapper = "ALTER FOREIGN DATA WRAPPER uw OPTIONS (ADD run 'ALTER FOREIGN DATA WRAPPER uw OPTIONS (ADD x ''1'')')";
    expect(&mut s, wrapper, "55000", changed);
    assert_eq!(rows(&mut s, "SELECT srvname, srvversion, srvoptions::text, srvacl::text FROM pg_foreign_server"), ["us|3|NULL|NULL"]);
    assert_eq!(rows(&mut s, "SELECT umoptions::text FROM pg_user_mapping"), ["NULL"]);
    assert_eq!(rows(&mut s, "SELECT fdwoptions::text FROM pg_foreign_data_wrapper"), ["NULL"]);

    // Changes that are undone, or are to something else, do not matter, and no check runs again.
    for (nested, stored) in [
        ("COMMENT ON SERVER us IS ''c''", "COMMENT ON SERVER us IS 'c'"),
        ("DO $d$ BEGIN ALTER SERVER us VERSION ''9''; RAISE ''z''; EXCEPTION WHEN OTHERS THEN END $d$",
            "DO $d$ BEGIN ALTER SERVER us VERSION '9'; RAISE 'z'; EXCEPTION WHEN OTHERS THEN END $d$"),
        ("SET LOCAL ROLE pg_monitor", "SET LOCAL ROLE pg_monitor"),
        ("ALTER FOREIGN DATA WRAPPER uw NO VALIDATOR", "ALTER FOREIGN DATA WRAPPER uw NO VALIDATOR"),
    ] {
        run(&mut s, &format!("ALTER SERVER us OPTIONS (ADD run '{nested}')"));
        assert_eq!(
            rows(&mut s, "SELECT option_value, srvversion FROM pg_foreign_server, pg_options_to_table(srvoptions)"),
            [format!("{stored}|3")]
        );
        run(&mut s, "ALTER FOREIGN DATA WRAPPER uw NO VALIDATOR; ALTER SERVER us OPTIONS (DROP run); ALTER FOREIGN DATA WRAPPER uw VALIDATOR uval");
    }
}

/// The name is looked up before the validator runs; one it takes meanwhile fails at the unique index of
/// the catalog, IF NOT EXISTS or not. Results from PostgreSQL 18.6.
#[test]
fn a_validator_that_takes_the_name_stops_the_statement() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FUNCTION uval(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ BEGIN
           IF $1[1] LIKE 'run=%' THEN EXECUTE substr($1[1], 5); END IF;
         END $$;
         CREATE FOREIGN DATA WRAPPER uw VALIDATOR uval;
         CREATE SERVER us FOREIGN DATA WRAPPER uw",
    );
    let server = rows(&mut s, "SELECT oid FROM pg_foreign_server").remove(0);
    for (sql, index, detail) in [
        ("CREATE SERVER n FOREIGN DATA WRAPPER uw OPTIONS (run 'CREATE SERVER n FOREIGN DATA WRAPPER uw')",
            "pg_foreign_server_name_index", "Key (srvname)=(n) already exists.".to_string()),
        ("CREATE SERVER IF NOT EXISTS n FOREIGN DATA WRAPPER uw OPTIONS (run 'CREATE SERVER n FOREIGN DATA WRAPPER uw')",
            "pg_foreign_server_name_index", "Key (srvname)=(n) already exists.".to_string()),
        ("CREATE USER MAPPING IF NOT EXISTS FOR public SERVER us OPTIONS (run 'CREATE USER MAPPING FOR public SERVER us')",
            "pg_user_mapping_user_server_index", format!("Key (umuser, umserver)=(0, {server}) already exists.")),
        ("CREATE FOREIGN DATA WRAPPER w2 VALIDATOR uval OPTIONS (run 'CREATE FOREIGN DATA WRAPPER w2')",
            "pg_foreign_data_wrapper_name_index", "Key (fdwname)=(w2) already exists.".to_string()),
    ] {
        let e = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
        assert_eq!(e.sqlstate.code(), "23505", "{sql}");
        assert_eq!(e.message, format!("duplicate key value violates unique constraint \"{index}\""), "{sql}");
        assert_eq!((e.detail.clone(), e.constraint.clone()), (Some(detail), Some(index.to_string())), "{sql}");
    }
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_foreign_server, pg_foreign_data_wrapper"), ["1"]);
    // The server is the one the statement looked up, whatever its name is now.
    run(&mut s, "CREATE USER MAPPING FOR public SERVER us OPTIONS (run 'ALTER SERVER us RENAME TO us3')");
    assert_eq!(rows(&mut s, "SELECT srvname FROM pg_user_mappings"), ["us3"]);
}

/// The warning about a new validator comes before anything that validator says. Results from PostgreSQL
/// 18.6.
#[test]
fn the_warning_about_a_new_validator_precedes_its_call() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FUNCTION uval(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'called'; END $$;
         CREATE FOREIGN DATA WRAPPER uw",
    );
    let out = s.simple_query("ALTER FOREIGN DATA WRAPPER uw VALIDATOR uval OPTIONS (ADD a '1')").expect("alter");
    assert_eq!(
        out.iter().flat_map(|o| &o.notices).map(|n| n.message.as_str()).collect::<Vec<_>>(),
        [
            "changing the foreign-data wrapper validator can cause the options for dependent objects to become invalid",
            "called",
        ]
    );
}

#[test]
fn truncate_over_a_foreign_member_fails_and_keeps_every_row() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER fw;
         CREATE SERVER fs FOREIGN DATA WRAPPER fw;
         CREATE TABLE par (a int); INSERT INTO par VALUES (1);
         CREATE FOREIGN TABLE ch (a int) SERVER fs;
         ALTER FOREIGN TABLE ch INHERIT par;
         CREATE TABLE q (a int) PARTITION BY LIST (a);
         CREATE FOREIGN TABLE fq PARTITION OF q FOR VALUES IN (1) SERVER fs;
         CREATE TABLE q2 PARTITION OF q FOR VALUES IN (2); INSERT INTO q VALUES (2)",
    );
    for sql in ["TRUNCATE par", "TRUNCATE q"] {
        expect(&mut s, sql, "55000", "foreign-data wrapper \"fw\" has no handler");
    }
    assert_eq!(rows(&mut s, "SELECT count(*) FROM q2"), ["1"]);
    run(&mut s, "ALTER FOREIGN TABLE ch NO INHERIT par");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM par"), ["1"]);
}

#[test]
fn a_foreign_key_is_not_cloned_onto_a_foreign_partition() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER fw;
         CREATE SERVER fs FOREIGN DATA WRAPPER fw;
         CREATE TABLE r (id int PRIMARY KEY);
         CREATE TABLE p (a int, FOREIGN KEY (a) REFERENCES r NOT ENFORCED) PARTITION BY LIST (a);
         CREATE TABLE p3 (a int, FOREIGN KEY (a) REFERENCES r) PARTITION BY LIST (a);
         CREATE FOREIGN TABLE ft (a int) SERVER fs;
         CREATE TABLE later (a int) PARTITION BY LIST (a);
         CREATE FOREIGN TABLE fl PARTITION OF later FOR VALUES IN (1) SERVER fs",
    );
    for sql in [
        "ALTER TABLE p ATTACH PARTITION ft FOR VALUES IN (1)",
        "CREATE FOREIGN TABLE ft2 PARTITION OF p FOR VALUES IN (2) SERVER fs",
        "CREATE FOREIGN TABLE ft3 PARTITION OF p3 FOR VALUES IN (2) SERVER fs",
        "ALTER TABLE later ADD FOREIGN KEY (a) REFERENCES r",
    ] {
        expect(&mut s, sql, "42809", "foreign key constraints are not supported on foreign tables");
    }
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_constraint WHERE conrelid = 'ft'::regclass"), ["0"]);
}

#[test]
fn index_and_constraint_commands_leave_foreign_members_alone() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FOREIGN DATA WRAPPER fw;
         CREATE SERVER fs FOREIGN DATA WRAPPER fw;
         CREATE TABLE q (a int) PARTITION BY LIST (a);
         CREATE FOREIGN TABLE fq PARTITION OF q FOR VALUES IN (1) SERVER fs;
         CREATE TABLE q2 PARTITION OF q FOR VALUES IN (2);
         CREATE INDEX qi ON q (a);
         CREATE TABLE par (a int);
         CREATE FOREIGN TABLE ch (a int) SERVER fs;
         ALTER FOREIGN TABLE ch INHERIT par",
    );
    for sql in [
        "ALTER TABLE par ADD CONSTRAINT k CHECK (a > 0)",
        "ALTER TABLE par ADD CONSTRAINT k2 CHECK (a > 0) NOT VALID",
        "ALTER TABLE par VALIDATE CONSTRAINT k2",
        "ALTER TABLE par ALTER a SET NOT NULL",
        "ALTER TABLE q ADD CONSTRAINT qk CHECK (a > 0)",
        "ALTER TABLE q ALTER a SET NOT NULL",
    ] {
        run(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT inhrelid::regclass::text FROM pg_inherits WHERE inhparent = 'qi'::regclass"), ["q2_a_idx"]);
    assert_eq!(
        rows(&mut s, "SELECT conname FROM pg_constraint WHERE conrelid = 'ch'::regclass AND convalidated ORDER BY 1"),
        ["k", "k2", "par_a_not_null"]
    );
}

#[test]
fn a_foreign_table_takes_comments_and_type_changes_like_postgresql() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    for sql in [
        "create foreign data wrapper w18",
        "create server s18 foreign data wrapper w18",
        "create foreign table ft18 (c1 int, c8 text) server s18",
        "comment on foreign table ft18 is 'x'",
        "create view v18 as select 1",
    ] {
        crate::support::execute(&mut s, sql);
    }
    let seen = |s: &mut _, sql: &str| crate::support::seen(s, sql);
    assert_eq!(seen(&mut s, "select obj_description('ft18'::regclass)"), "x");
    assert_eq!(seen(&mut s, "comment on foreign table v18 is 'x'"), "42809 \"v18\" is not a foreign table");
    crate::support::execute(&mut s, "create table use18 (x ft18)");
    assert_eq!(
        seen(&mut s, "alter foreign table ft18 alter column c8 type int"),
        "0A000 cannot alter foreign table \"ft18\" because column \"use18.x\" uses its row type"
    );
    crate::support::execute(&mut s, "drop table use18");
    // Nothing is stored, so no cast is looked for.
    crate::support::execute(&mut s, "alter foreign table ft18 alter column c8 type int");
    crate::support::execute(&mut s, "create table pt18 (c1 int, c8 text) partition by list (c1)");
    crate::support::execute(&mut s, "create foreign table pc18 partition of pt18 for values in (1) server s18");
    assert_eq!(seen(&mut s, "alter table pt18 alter column c8 type char(9) using '0'"), "42809 \"pc18\" is not a table");
}
