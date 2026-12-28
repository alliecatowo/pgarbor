use crate::support::{execute, session};
use pgarbor::Database;

/// PostgreSQL 18.6: a `USING .. AS x` alias belongs to its join's subtree, so it stays visible to
/// the joins above it and to nothing beside it.
#[test]
fn using_alias_is_visible_to_every_enclosing_join() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for table in ["a(id int)", "b(id int)", "c(x int)", "d(id int)"] {
        execute(&mut s, &format!("CREATE TABLE {table}"));
    }
    let ab = "a JOIN b USING (id) AS ab";
    let mut wrong = Vec::new();
    for (sql, expected) in [
        (format!("SELECT ab.id FROM {ab} JOIN c ON true JOIN d ON ab.id = d.id"), None),
        (format!("SELECT ab.id FROM d JOIN ({ab} JOIN c ON true) ON ab.id = d.id"), None),
        (format!("SELECT ab.id FROM {ab} JOIN c ON true JOIN d USING (id)"), None),
        (format!("SELECT 1 FROM {ab} JOIN c ON true JOIN LATERAL (SELECT ab.id) s ON true"), None),
        (format!("SELECT 1 FROM {ab}, LATERAL (SELECT ab.id) s"), None),
        (format!("SELECT ab.id FROM ({ab} JOIN c ON true) j"), Some("42P01")),
        (format!("SELECT 1 FROM ({ab}) x JOIN d ON ab.id = d.id"), Some("42P01")),
        (format!("SELECT 1 FROM {ab}, c JOIN d ON ab.id = d.id"), Some("42P01")),
        (format!("SELECT 1 FROM c JOIN d ON ab.id = d.id, {ab}"), Some("42P01")),
        ("SELECT 1 FROM (a CROSS JOIN c) AS j, c AS e JOIN d ON j.id = d.id".to_string(), Some("42P01")),
        (format!("SELECT 1 FROM {ab} JOIN c ON true JOIN d AS ab ON true"), Some("42712")),
        (format!("SELECT 1 FROM {ab} JOIN c ON true JOIN (d JOIN d AS ab ON true) ON true"), Some("42712")),
    ] {
        let got = s.simple_query(&sql).err().map(|e| (e.sqlstate.code().to_string(), e.message.clone()));
        if got.as_ref().map(|g| g.0.as_str()) != expected {
            wrong.push((sql, got));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
