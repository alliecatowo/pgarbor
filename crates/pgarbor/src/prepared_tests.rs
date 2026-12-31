use super::*;
use crate::database::Database;
use crate::types::SessionOptions;
use pgarbor_types::Datum;

fn stub(name: &str) -> PreparedStatement {
    PreparedStatement {
        views: Vec::new(),
        name: name.to_string(),
        text: format!("SELECT {name}"),
        raw: None,
        cursor: None,
        declared: Vec::new(),
        param_types: Vec::new(),
        columns: None,
        bound: None,
        catalog_version: CatalogVersion::default(),
        generic_plan: None,
        generic_cost: None,
        from_sql: false,
        prepare_time: 0,
        generic_plans: 0,
        custom_plans: 0,
        total_custom_cost: 0.0,
        query_id: None,
        bound_path: ResolvedSearchPath::default(),
        bound_replica: false,
        bound_role: None,
        bound_snapshot: None,
    }
}

fn col(type_oid: Oid, type_mod: i32) -> ColumnInfo {
    ColumnInfo {
        name: "a".to_string(),
        type_oid,
        type_mod,
        type_len: 4,
        table_oid: 0,
        column_attnum: 0,
        record_shape: -1,
    }
}

#[test]
fn store_put_get_remove_names_clear() {
    let mut store = PreparedStore::default();
    store.put(stub("b"));
    store.put(stub("a"));
    store.put(stub(""));
    assert!(store.get("a").is_some());
    assert!(store.get("").is_some());
    assert!(store.get("zz").is_none());
    assert_eq!(store.names(), vec!["a".to_string(), "b".to_string()]);
    assert!(store.remove("a").is_some());
    assert!(store.remove("a").is_none());
    assert_eq!(store.names(), vec!["b".to_string()]);
    assert!(store.remove("").is_some());
    store.clear();
    assert!(store.names().is_empty());
    assert!(store.get("").is_none());
}

#[test]
fn store_invalidation_flag() {
    let mut store = PreparedStore::default();
    assert!(!store.is_invalidated());
    store.note_invalidation();
    assert!(store.is_invalidated());
}

#[test]
fn statement_errors_carry_pg_sqlstates() {
    let missing = missing_statement("p");
    assert_eq!(missing.sqlstate.code(), "26000");
    assert_eq!(missing.message, "prepared statement \"p\" does not exist");
    let dup = duplicate_statement("p");
    assert_eq!(dup.sqlstate.code(), "42P05");
    assert_eq!(dup.message, "prepared statement \"p\" already exists");
}

#[test]
fn plan_choice_follows_auto_rules_and_force_settings() {
    let wants_generic = |mode, custom_plans, param_count| {
        !crate::plancache::choose_custom_plan(mode, param_count, custom_plans, 0.0, None)
    };
    assert!(wants_generic("auto", 0, 0));
    assert!(!wants_generic("auto", 0, 1));
    assert!(!wants_generic("auto", 4, 1));
    assert!(wants_generic("auto", 5, 1));
    assert!(!wants_generic("force_custom_plan", 9, 1));
    assert!(wants_generic("force_generic_plan", 0, 1));
}

#[test]
fn row_shape_changes_are_detected() {
    let same = vec![col(23, -1)];
    assert!(!row_type_changed(&same, &[col(23, -1)]));
    assert!(row_type_changed(&same, &[]));
    assert!(row_type_changed(&same, &[col(25, -1)]));
    assert!(row_type_changed(&same, &[col(23, 4)]));
    assert!(!row_type_changed(&[], &[]));
}

#[test]
fn command_names_for_read_only_messages() {
    assert_eq!(command_name(&BoundStatement::Empty), "EXECUTE");
}

#[test]
fn cursor_commands_prepare_and_execute_over_the_extended_path() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("BEGIN; DECLARE c CURSOR FOR SELECT 1").unwrap();
    let described = s.prepare("f", "-- next\nfetch c", &[]).unwrap();
    assert_eq!(described.columns.map(|c| c.len()), Some(1));
    assert_eq!(s.execute_prepared("f", &[]).unwrap().rows().len(), 1);
    assert!(cursor_command("SELECT 1", Lexing::default(), &mut Vec::new()).unwrap().is_none());
}

#[test]
fn cursor_commands_are_lexed_once_under_the_settings_at_parse_time() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("SET standard_conforming_strings = off; SET escape_string_warning = off; BEGIN").unwrap();
    s.prepare("d", r"DECLARE c CURSOR FOR SELECT 'a\'b'", &[]).unwrap();
    // Bind and Execute run what Parse read, whatever the settings are by then.
    s.simple_query("SET standard_conforming_strings = on").unwrap();
    s.execute_prepared("d", &[]).unwrap();
    s.prepare("f", "FETCH c", &[]).unwrap();
    assert_eq!(s.execute_prepared("f", &[]).unwrap().rows()[0][0], Datum::text("a'b"));
}

#[test]
fn rule_actions_take_new_star_notify_and_a_with_list() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE t (a int)",
        "CREATE TABLE l (a int)",
        "CREATE RULE n AS ON INSERT TO t DO ALSO NOTIFY x",
        "CREATE RULE r AS ON INSERT TO t DO INSTEAD INSERT INTO l VALUES (new.*)",
        "DROP RULE n ON t",
        "WITH w AS (SELECT 7 AS v) INSERT INTO t SELECT v FROM w",
    ] {
        let out = s.simple_query(sql).expect(sql);
        assert!(!out.is_empty(), "{sql}");
    }
    let out = s.simple_query("SELECT a FROM l").unwrap();
    assert_eq!(out.last().unwrap().result.rows().len(), 1);
}

#[test]
fn parse_prepared_text_counts_statements() {
    assert!(parse_prepared_text("", Lexing::default(), &mut Vec::new()).unwrap().is_none());
    assert!(parse_prepared_text("SELECT 1", Lexing::default(), &mut Vec::new()).unwrap().is_some());
    let err = parse_prepared_text("SELECT 1; SELECT 2", Lexing::default(), &mut Vec::new()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "cannot insert multiple commands into a prepared statement");
}

#[test]
fn sql_prepare_execute_returns_inner_tag() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("PREPARE p AS SELECT $1::int").unwrap();
    let out = s.simple_query("EXECUTE p(5)").unwrap();
    let last = out.last().unwrap();
    assert_eq!(last.result.tag(), "SELECT 1");
    assert_eq!(last.result.rows().len(), 1);
}

#[test]
fn duplicate_sql_prepare_is_42p05() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("PREPARE p AS SELECT 1").unwrap();
    let err = s.simple_query("PREPARE p AS SELECT 1").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P05");
    let err = s.simple_query("EXECUTE nope").unwrap_err();
    assert_eq!(err.sqlstate.code(), "26000");
}
