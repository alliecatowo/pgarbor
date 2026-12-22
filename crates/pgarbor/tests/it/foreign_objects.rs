//! FOREIGN DATA WRAPPER, SERVER and USER MAPPING as catalog objects. Expected values were read from
//! PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

fn failure(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
    (e.sqlstate.code().to_string(), e.message)
}

fn rows(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| r.iter().map(|v| v.as_str().unwrap_or("NULL").to_string()).collect::<Vec<_>>().join("|"))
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
    assert_eq!(rows(&mut s, "SELECT fdwoptions FROM pg_foreign_data_wrapper"), [r#"{a=9,b=2,set=x,"sel ect="}"#]);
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
    assert_eq!(rows(&mut s, "SELECT srvname, srvtype, srvversion, srvoptions FROM pg_foreign_server"), ["s1|t|NULL|{host=h}"]);
    assert_eq!(rows(&mut s, "SELECT srvname, usename, umoptions FROM pg_user_mappings"), ["s1|public|{user=u}"]);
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
    assert_eq!(rows(&mut s, "SELECT srvoptions FROM pg_foreign_server"), ["{good=1}"]);
    assert_eq!(failure(&mut s, "DROP FUNCTION uval(text[], oid)").0, "2BP01");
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
    assert_eq!(rows(&mut s, "SELECT usename, umoptions FROM pg_user_mappings"), ["postgres|NULL"]);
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
    assert_eq!(rows(&mut s, "SELECT srvacl FROM pg_foreign_server WHERE srvname = 's1'"), ["{a=U*/a}"]);
    assert_eq!(
        rows(&mut s, "SELECT has_server_privilege('a', 's1', 'USAGE'), has_foreign_data_wrapper_privilege('a', 'w1', 'USAGE')"),
        ["t|t"]
    );
    let e = s.simple_query("DROP ROLE a").err().expect("role in use");
    let detail = e.detail.unwrap_or_default();
    for line in ["privileges for foreign-data wrapper w1", "owner of server sx", "owner of user mapping for a on server s1"] {
        assert!(detail.lines().any(|l| l == line), "{line} in {detail}");
    }
}
