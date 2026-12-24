//! ALTER TABLE .. DISABLE | ENABLE RULE: a disabled rule does not fire, and naming a rule the relation does
//! not have is 42704 (PG `EnableDisableRule`, `rewriteDefine.c`).
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

/// The single text value of a one-row query.
fn value(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows[0][0].as_str().unwrap_or("NULL").to_string(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn disabled_rule_does_not_fire_until_enabled() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE TABLE t (a int); CREATE TABLE log (a int);");
    run(&mut s, "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a);");
    run(&mut s, "ALTER TABLE t DISABLE RULE r;");
    run(&mut s, "INSERT INTO t VALUES (1);");
    assert_eq!(value(&mut s, "SELECT count(*)::text FROM log"), "0");
    run(&mut s, "ALTER TABLE t ENABLE RULE r;");
    run(&mut s, "INSERT INTO t VALUES (2);");
    assert_eq!(value(&mut s, "SELECT count(*)::text FROM log"), "1");
    run(&mut s, "ALTER TABLE t ENABLE ALWAYS RULE r;");
    run(&mut s, "INSERT INTO t VALUES (3);");
    assert_eq!(value(&mut s, "SELECT count(*)::text FROM log"), "2");
}

#[test]
fn enable_or_disable_of_a_missing_rule_is_undefined_object() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE TABLE t (a int);");
    let e = s.simple_query("ALTER TABLE t DISABLE RULE nope;").err().expect("error");
    assert_eq!(e.sqlstate.code(), "42704");
    assert_eq!(e.message, "rule \"nope\" for relation \"t\" does not exist");
}

#[test]
fn on_conflict_into_a_table_with_an_insert_rule_is_refused_before_the_arbiter_check() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE TABLE t (a int); CREATE TABLE log (a int);");
    run(&mut s, "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a);");
    // The rewriter refuses the statement (0A000) before the planner would find that no index arbitrates.
    let e = s.simple_query("INSERT INTO t VALUES (1) ON CONFLICT (a) DO NOTHING;").err().expect("error");
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(
        e.message,
        "INSERT with ON CONFLICT clause cannot be used with table that has INSERT or UPDATE rules"
    );
}

#[test]
fn a_non_view_rule_cannot_be_renamed_to_return() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(&mut s, "CREATE TABLE t (a int);");
    run(&mut s, "CREATE RULE r AS ON INSERT TO t DO INSTEAD NOTHING;");
    let e = s.simple_query("ALTER RULE r ON t RENAME TO \"_RETURN\";").err().expect("error");
    assert_eq!(e.sqlstate.code(), "42P17");
    assert_eq!(e.message, "non-view rule for \"t\" must not be named \"_RETURN\"");
}
