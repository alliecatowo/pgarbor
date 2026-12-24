//! A JSON `DEFAULT` of a SQL/JSON function is coerced to the RETURNING type when it is used, and `::type COLLATE`
//! parses in a DEFAULT. The expected values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use support::{rows, session};

#[test]
fn unused_default_that_does_not_fit_is_no_error() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let found = r#"SELECT JSON_QUERY(jsonb '{"a":"x"}', '$.a' RETURNING char(2) OMIT QUOTES DEFAULT '"bbbb"'::jsonb ON EMPTY)"#;
    assert_eq!(rows(&mut s, found).len(), 1);
    let used = r#"SELECT JSON_QUERY(jsonb '{}', '$.a' RETURNING char(2) DEFAULT '"bb"'::jsonb ON EMPTY)"#;
    let e = s.simple_query(used).unwrap_err();
    assert_eq!(e.message, "could not coerce ON EMPTY expression (DEFAULT) to the RETURNING type");
    let cast = r#"SELECT JSON_QUERY(jsonb '{}', '$.a' RETURNING int[] DEFAULT (1)::text COLLATE "C" ON EMPTY)"#;
    let e = s.simple_query(cast).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("malformed array literal: \"1\""));
}

/// PG adds the coercion of a DEFAULT as an explicit cast, so a stored view prints it.
#[test]
fn a_stored_view_prints_the_cast_of_a_default() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (i, (returning, default, printed)) in [
        ("int", "'7'::text", "('7'::text)::integer"),
        ("bigint", "1", "(1)::bigint"),
        ("int", "'7'", "7"),
        ("varchar(5)", "'abc'::text", "('abc'::text)::character varying(5)"),
        ("int[]", "'{1}'::text", "('{1}'::text)::integer[]"),
        ("int", "true", "(true)::integer"),
    ]
    .into_iter()
    .enumerate()
    {
        s.simple_query(&format!("create view v{i} as select json_value(jsonb '{{}}', '$.a' returning {returning} default {default} on empty) as c"))
            .expect("view");
        let found = format!("select position($p$DEFAULT {printed} ON EMPTY$p$ in pg_get_viewdef('v{i}')) > 0");
        assert_eq!(rows(&mut s, &found), rows(&mut s, "select true"), "{default} as {returning}");
    }
}

/// PG prints the alias of a JSON_TABLE whenever one was written, also the default name.
#[test]
fn a_written_alias_of_json_table_is_printed() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let table = "json_table(jsonb '1', '$' columns (v int path '$'))";
    for (view, alias, printed) in [("a", " as json_table", r#") "json_table";"#), ("b", "", ");")] {
        s.simple_query(&format!("create view {view} as select v from {table}{alias}")).expect("view");
        let found = format!("select right(pg_get_viewdef('{view}'), {}) = $p${printed}$p$", printed.len());
        assert_eq!(rows(&mut s, &found), rows(&mut s, "select true"), "{alias}");
    }
}
