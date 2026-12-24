use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn count(session: &mut Session, sql: &str) -> i64 {
    let result = session.simple_query(sql).expect("catalog query");
    match &result[0].result {
        StatementResult::Rows { rows, .. } => match rows.as_slice() {
            [row] => match row.as_slice() {
                [Datum::Int8(count)] => *count,
                other => panic!("expected one count, got {other:?}"),
            },
            other => panic!("expected one row, got {other:?}"),
        },
        other => panic!("expected rows, got {other:?}"),
    }
}

const CONFIGS: &str = "SELECT count(*) FROM pg_ts_config WHERE cfgname = 'copy_en'";
const MAPPINGS: &str =
    "SELECT count(*) FROM pg_ts_config_map m JOIN pg_ts_config c ON c.oid = m.mapcfg WHERE c.cfgname = 'copy_en'";

#[test]
fn text_search_configuration_ddl_uses_the_transaction_snapshot() {
    let db = Database::in_memory().expect("database");
    let mut writer = db.session("main", SessionOptions::default()).expect("writer");
    let mut reader = db.session("main", SessionOptions::default()).expect("reader");

    writer.simple_query("BEGIN").unwrap();
    let created = writer
        .simple_query("CREATE TEXT SEARCH CONFIGURATION copy_en (COPY = pg_catalog.english)")
        .unwrap();
    assert_eq!(created[0].result.tag(), "CREATE TEXT SEARCH CONFIGURATION");
    assert_eq!(count(&mut writer, MAPPINGS), 19);
    assert_eq!(count(&mut reader, CONFIGS), 0);
    writer.simple_query("ROLLBACK").unwrap();
    assert_eq!(count(&mut writer, CONFIGS), 0);

    writer
        .simple_query("CREATE TEXT SEARCH CONFIGURATION copy_en (COPY = english)")
        .unwrap();
    writer.simple_query("BEGIN; SAVEPOINT before_drop").unwrap();
    writer
        .simple_query("ALTER TEXT SEARCH CONFIGURATION copy_en DROP MAPPING FOR asciiword, asciiword")
        .unwrap();
    assert_eq!(count(&mut writer, MAPPINGS), 18);
    assert_eq!(count(&mut reader, MAPPINGS), 19);
    writer.simple_query("ROLLBACK TO before_drop; COMMIT").unwrap();
    assert_eq!(count(&mut writer, MAPPINGS), 19);

    writer.simple_query("DROP TEXT SEARCH CONFIGURATION copy_en").unwrap();
    assert_eq!(count(&mut reader, CONFIGS), 0);
}

#[test]
fn text_search_configuration_failures_and_notices() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    for (sql, state, message) in [
        (
            "CREATE TEXT SEARCH CONFIGURATION c ()",
            "42601",
            "syntax error at or near \")\"",
        ),
        (
            "CREATE TEXT SEARCH CONFIGURATION c (PARSER = default, COPY = english)",
            "42601",
            "cannot specify both PARSER and COPY options",
        ),
        (
            "CREATE TEXT SEARCH CONFIGURATION c (foo = default)",
            "42601",
            "text search configuration parameter \"foo\" not recognized",
        ),
        (
            "CREATE TEXT SEARCH CONFIGURATION c (PARSER = missing)",
            "42704",
            "text search parser \"missing\" does not exist",
        ),
        (
            "CREATE TEXT SEARCH CONFIGURATION c (COPY = missing)",
            "42704",
            "text search configuration \"missing\" does not exist",
        ),
    ] {
        let error = s.simple_query(sql).unwrap_err();
        assert_eq!(error.sqlstate.code(), state, "{sql}");
        assert_eq!(error.message, message, "{sql}");
    }

    s.simple_query("CREATE TEXT SEARCH CONFIGURATION copy_en (PARSER = pg_catalog.default)")
        .unwrap();
    let duplicate = s
        .simple_query("CREATE TEXT SEARCH CONFIGURATION copy_en (COPY = english)")
        .unwrap_err();
    assert_eq!(duplicate.sqlstate.code(), "23505");
    assert_eq!(duplicate.constraint.as_deref(), Some("pg_ts_config_cfgname_index"));
    assert_eq!(count(&mut s, MAPPINGS), 0);

    s.simple_query("ALTER TEXT SEARCH CONFIGURATION copy_en ADD MAPPING FOR asciiword WITH simple, english_stem")
        .unwrap();
    assert_eq!(count(&mut s, MAPPINGS), 2);
    let missing = s
        .simple_query("ALTER TEXT SEARCH CONFIGURATION copy_en DROP MAPPING FOR asciiword, email")
        .unwrap_err();
    assert_eq!(missing.sqlstate.code(), "42704");
    assert_eq!(missing.message, "mapping for token type \"email\" does not exist");
    assert_eq!(count(&mut s, MAPPINGS), 2);

    let unknown = s
        .simple_query("ALTER TEXT SEARCH CONFIGURATION copy_en DROP MAPPING IF EXISTS FOR bogus")
        .unwrap_err();
    assert_eq!(unknown.sqlstate.code(), "22023");
    let result = s
        .simple_query("ALTER TEXT SEARCH CONFIGURATION copy_en DROP MAPPING IF EXISTS FOR email")
        .unwrap();
    assert_eq!(
        result[0].notices[0].message,
        "mapping for token type \"email\" does not exist, skipping"
    );
}

#[test]
fn text_search_configuration_moves_with_its_mappings_and_schema_dependency() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE SCHEMA ts_config_schema;
         CREATE ROLE ts_config_owner;
         CREATE TEXT SEARCH CONFIGURATION copy_en (PARSER = default);
         ALTER TEXT SEARCH CONFIGURATION copy_en ADD MAPPING FOR asciiword WITH simple, english_stem;
         ALTER TEXT SEARCH CONFIGURATION copy_en ALTER MAPPING REPLACE english_stem WITH swedish_stem;
         ALTER TEXT SEARCH CONFIGURATION copy_en SET SCHEMA ts_config_schema;
         ALTER TEXT SEARCH CONFIGURATION ts_config_schema.copy_en OWNER TO ts_config_owner;",
    )
    .unwrap();

    let out = s
        .simple_query(
            "SELECT d.dictname
           FROM pg_ts_config c
           JOIN pg_namespace n ON n.oid = c.cfgnamespace
           JOIN pg_roles r ON r.oid = c.cfgowner
           JOIN pg_ts_config_map m ON m.mapcfg = c.oid
           JOIN pg_ts_dict d ON d.oid = m.mapdict
          WHERE c.cfgname = 'copy_en'
            AND n.nspname = 'ts_config_schema' AND r.rolname = 'ts_config_owner'
          ORDER BY m.mapseqno",
        )
        .unwrap();
    let StatementResult::Rows { rows, .. } = &out[0].result else {
        panic!("expected mapping rows");
    };
    assert_eq!(
        rows,
        &[
            vec![Datum::Text("simple".into())],
            vec![Datum::Text("swedish_stem".into())]
        ]
    );

    s.simple_query("ALTER TEXT SEARCH CONFIGURATION ts_config_schema.copy_en RENAME TO moved")
        .unwrap();
    let dependent = s.simple_query("DROP SCHEMA ts_config_schema").unwrap_err();
    assert_eq!(dependent.sqlstate.code(), "2BP01");
    s.simple_query("DROP SCHEMA ts_config_schema CASCADE; DROP ROLE ts_config_owner")
        .unwrap();
    assert_eq!(
        count(&mut s, "SELECT count(*) FROM pg_ts_config WHERE cfgname = 'moved'"),
        0
    );
}

fn value(session: &mut Session, sql: &str) -> Datum {
    let result = session.simple_query(sql).expect(sql);
    match &result[0].result {
        StatementResult::Rows { rows, .. } => rows[0][0].clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn user_dictionaries_and_configurations_resolve_by_name() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE SCHEMA app").unwrap();
    s.simple_query("CREATE TEXT SEARCH DICTIONARY app.stem (template = snowball, language = english, stopwords = english)")
        .unwrap();
    s.simple_query("CREATE TEXT SEARCH CONFIGURATION app.\"Docs\" (COPY = english)").unwrap();

    assert_eq!(
        value(&mut s, "SELECT ts_lexize('app.stem', 'Running')::text"),
        Datum::Text("{run}".to_string())
    );
    // Not on the search path: invisible until the schema is added.
    let invisible = "SELECT pg_ts_dict_is_visible(oid) FROM pg_ts_dict WHERE dictname = 'stem'";
    assert_eq!(value(&mut s, invisible), Datum::Bool(false));
    s.simple_query("SET search_path = app, public").unwrap();
    assert_eq!(value(&mut s, invisible), Datum::Bool(true));

    s.simple_query("SET default_text_search_config = '\"Docs\"'").unwrap();
    assert_eq!(value(&mut s, "SELECT current_setting('default_text_search_config')"), Datum::Text("app.\"Docs\"".to_string()));
    s.simple_query("RESET default_text_search_config").unwrap();
    assert_eq!(
        value(&mut s, "SELECT current_setting('default_text_search_config')"),
        Datum::Text("pg_catalog.english".to_string())
    );
}

#[test]
fn user_text_search_parsers_and_templates_run_the_built_in_functions() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    for sql in [
        "CREATE TEXT SEARCH PARSER p (start = prsd_start, gettoken = prsd_nexttoken, end = prsd_end, \
         lextypes = prsd_lextype)",
        "CREATE TEXT SEARCH TEMPLATE t (lexize = dsimple_lexize)",
        "CREATE TEXT SEARCH DICTIONARY d (template = t)",
        "CREATE TEXT SEARCH CONFIGURATION c (parser = p)",
        "ALTER TEXT SEARCH CONFIGURATION c ADD MAPPING FOR asciiword WITH d",
    ] {
        s.simple_query(sql).expect(sql);
    }
    let words = "SELECT count(*) FROM unnest(to_tsvector('c', 'Two Words'))";
    assert_eq!(count(&mut s, words), 2);
    let address = "SELECT count(*) FROM pg_get_object_address('text search template', '{t}', '{}') a, \
                   pg_identify_object(a.classid, a.objid, 0) i WHERE i.identity = 'public.t'";
    assert_eq!(count(&mut s, address), 1);

    for (sql, message) in [
        // A template without an init method takes no options.
        ("CREATE TEXT SEARCH DICTIONARY e (template = t, x = 1)", "text search template \"t\" does not accept options"),
        // A parser without a headline method cannot make headlines.
        ("SELECT ts_headline('c', 'a', 'a'::tsquery)", "text search parser does not support headline creation"),
        ("CREATE TEXT SEARCH PARSER q (\"Start\" = prsd_start)", "text search parser parameter \"Start\" not recognized"),
        ("SELECT pg_get_object_address('toast table', '{x}', '{}')", "unsupported object type \"toast table\""),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.message, message, "{sql}");
    }
    let error = s.simple_query("DROP TEXT SEARCH TEMPLATE t").expect_err("dictionary depends on it");
    assert_eq!(error.sqlstate.code(), "2BP01");
    s.simple_query("DROP TEXT SEARCH TEMPLATE t CASCADE").expect("cascade");
}
