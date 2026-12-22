//! Stored views, policies, rules and routine bodies keep the qualifier of a column of an enclosing query, so the
//! text means the same when it is bound again (expectations taken from PostgreSQL 18.6).

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn database(setup: &[&str]) -> (Database, Session) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in setup {
        execute(&mut s, sql);
    }
    (db, s)
}

const TABLES: &[&str] = &[
    "CREATE TABLE t(id int, v int)",
    "CREATE TABLE other(id int, k int)",
    "INSERT INTO t VALUES (1, 1), (7, 7)",
    "INSERT INTO other VALUES (7, 1)",
];

fn ints(s: &mut Session, sql: &str) -> Vec<Vec<i64>> {
    let int = |d: &Datum| match d {
        Datum::Int4(n) => i64::from(*n),
        Datum::Int8(n) => *n,
        other => panic!("{sql}: {other:?}"),
    };
    rows(s, sql).iter().map(|r| r.iter().map(int).collect()).collect()
}

fn text(s: &mut Session, sql: &str) -> String {
    match &rows(s, sql)[0][0] {
        Datum::Text(t) => t.to_string(),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn views_keep_the_qualifier_of_outer_columns() {
    let (_db, mut s) = database(TABLES);
    for (query, expected) in [
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = t.id)", vec![vec![7]]),
        ("SELECT id FROM t x WHERE id IN (SELECT x.id FROM other WHERE other.id = x.id)", vec![vec![7]]),
        ("SELECT id FROM t WHERE id = ANY (ARRAY(SELECT id FROM other WHERE id = t.id))", vec![vec![7]]),
        ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t i WHERE EXISTS (SELECT 1 FROM other WHERE id = t.id AND i.id = id))", vec![vec![7]]),
        ("SELECT id FROM t WHERE EXISTS (SELECT id FROM other WHERE id = t.id UNION SELECT 1 FROM other WHERE id < t.id)", vec![vec![7]]),
        ("SELECT id FROM generate_series(1, 9) id WHERE EXISTS (SELECT 1 FROM other WHERE other.id = id.id)", vec![vec![7]]),
        ("WITH w AS (SELECT id FROM t) SELECT id FROM w WHERE EXISTS (SELECT 1 FROM other WHERE other.id = w.id)", vec![vec![7]]),
        ("SELECT id, (SELECT count(*) FROM other WHERE other.id = t.id) FROM t ORDER BY id", vec![vec![1, 0], vec![7, 1]]),
    ] {
        for kind in ["VIEW", "MATERIALIZED VIEW"] {
            execute(&mut s, &format!("CREATE {kind} q AS {query}"));
            assert_eq!(ints(&mut s, "SELECT * FROM q"), expected, "{kind} {query}");
            execute(&mut s, &format!("DROP {kind} q"));
        }
    }
    execute(&mut s, "CREATE VIEW q AS SELECT id, (SELECT max(k) FROM other WHERE other.id = t.id), (SELECT t.id) AS i FROM t");
    assert_eq!(
        text(&mut s, "SELECT pg_get_viewdef('q')"),
        " SELECT id,\n    ( SELECT max(other.k) AS max\n           FROM other\n          WHERE (other.id = t.id)) AS max,\
         \n    ( SELECT t.id) AS i\n   FROM t;"
    );
}

#[test]
fn sort_keys_are_not_taken_for_output_columns() {
    let (_db, mut s) = database(TABLES);
    for (query, expected, key) in [
        ("SELECT -v AS v, id FROM t ORDER BY t.v", vec![vec![-1, 1], vec![-7, 7]], "ORDER BY t.v;"),
        ("SELECT -id AS id FROM t ORDER BY t.id DESC", vec![vec![-7], vec![-1]], "ORDER BY t.id DESC;"),
        ("SELECT -id AS id FROM t ORDER BY (t.*).id", vec![vec![-1], vec![-7]], "ORDER BY t.id;"),
        ("SELECT DISTINCT ON (t.v) -v AS v FROM t ORDER BY t.v", vec![vec![-1], vec![-7]], "ORDER BY t.v;"),
        ("SELECT id AS v FROM t ORDER BY id", vec![vec![1], vec![7]], "ORDER BY id;"),
        ("SELECT -v AS v FROM t GROUP BY t.v ORDER BY t.v", vec![vec![-1], vec![-7]], "GROUP BY v\n  ORDER BY t.v;"),
    ] {
        execute(&mut s, &format!("CREATE VIEW q AS {query}"));
        assert_eq!(ints(&mut s, "SELECT * FROM q"), expected, "{query}");
        let def = text(&mut s, "SELECT pg_get_viewdef('q')");
        assert!(def.ends_with(key), "{def}");
        execute(&mut s, "DROP VIEW q");
    }
    execute(&mut s, "CREATE VIEW q(id) AS SELECT v FROM t ORDER BY t.id");
    assert_eq!(text(&mut s, "SELECT pg_get_viewdef('q')"), " SELECT v AS id\n   FROM t\n  ORDER BY t.id;");
    execute(&mut s, "ALTER VIEW q RENAME COLUMN id TO z");
    assert_eq!(text(&mut s, "SELECT pg_get_viewdef('q')"), " SELECT v AS z\n   FROM t\n  ORDER BY id;");
}

#[test]
fn policies_hide_rows_before_and_after_renames() {
    let (_db, mut s) = database(TABLES);
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.t(id int, v int)",
        "INSERT INTO s.t VALUES (1, 1)",
        "CREATE ROLE reader",
        "GRANT USAGE ON SCHEMA s TO reader",
        "GRANT ALL ON t, other, s.t TO reader",
        "CREATE POLICY p ON t USING (EXISTS (SELECT 1 FROM other WHERE other.id = t.id)) \
         WITH CHECK (v IN (SELECT k FROM other WHERE k = v))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
    ] {
        execute(&mut s, sql);
    }
    let visible = |s: &mut Session, table: &str| {
        execute(s, "SET ROLE reader");
        let seen = ints(s, &format!("SELECT * FROM {table}"));
        execute(s, "RESET ROLE");
        seen
    };
    assert_eq!(visible(&mut s, "t"), [[7, 7]]);
    execute(&mut s, "SET ROLE reader");
    execute(&mut s, "INSERT INTO t VALUES (7, 1)");
    let refused = s.simple_query("INSERT INTO t VALUES (7, 5)").expect_err("the policy forbids v = 5");
    assert_eq!(&refused.sqlstate.0, b"42501");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "DELETE FROM t WHERE v = 1 AND id = 7");

    execute(&mut s, "ALTER TABLE other RENAME COLUMN id TO key");
    execute(&mut s, "ALTER TABLE t RENAME COLUMN id TO key");
    execute(&mut s, "ALTER TABLE other RENAME TO o");
    assert_eq!(visible(&mut s, "t"), [[7, 7]]);
    // The table takes the name of the one in its sub-select.
    execute(&mut s, "ALTER TABLE o SET SCHEMA s");
    execute(&mut s, "ALTER TABLE t RENAME TO o");
    assert_eq!(visible(&mut s, "o"), [[7, 7]]);
    // Another table of the same name inside the sub-select.
    execute(&mut s, "ALTER TABLE o RENAME TO t");
    execute(&mut s, "ALTER POLICY p ON t USING (EXISTS (SELECT 1 FROM s.t WHERE id = key))");
    assert_eq!(visible(&mut s, "t"), [[1, 1]]);
    let qual = text(&mut s, "SELECT qual FROM pg_policies");
    assert_eq!(qual, "(EXISTS ( SELECT 1\n   FROM s.t t_1\n  WHERE (t_1.id = t.key)))");
}

#[test]
fn views_follow_renames_of_same_named_columns_and_tables() {
    let (_db, mut s) = database(TABLES);
    for sql in [
        "CREATE SCHEMA s",
        "CREATE VIEW q AS SELECT id, (SELECT max(k) FROM other WHERE other.id = t.id) AS m FROM t",
        "CREATE VIEW over AS SELECT id FROM q WHERE EXISTS (SELECT 1 FROM other WHERE other.id = q.id)",
        "CREATE VIEW nested AS SELECT id FROM (SELECT id FROM t WHERE v > 0) x WHERE x.id IN (SELECT id FROM other)",
        "CREATE VIEW composite AS SELECT (t).id FROM t WHERE row(t.*) IS NOT NULL",
        "ALTER TABLE other RENAME COLUMN id TO key",
        "ALTER TABLE t RENAME COLUMN id TO key",
        "ALTER VIEW q RENAME COLUMN id TO q_id",
    ] {
        execute(&mut s, sql);
    }
    let check = |s: &mut Session| {
        assert_eq!(ints(s, "SELECT id FROM over"), [[7]]);
        assert_eq!(ints(s, "SELECT id FROM nested"), [[7]]);
        assert_eq!(ints(s, "SELECT id FROM composite ORDER BY 1"), [[1], [7]]);
    };
    check(&mut s);
    assert_eq!(
        text(&mut s, "SELECT pg_get_viewdef('q')"),
        " SELECT key AS q_id,\n    ( SELECT max(other.k) AS max\n           FROM other\n          WHERE (other.key = t.key)) AS m\n   FROM t;"
    );
    execute(&mut s, "ALTER TABLE other SET SCHEMA s");
    execute(&mut s, "ALTER TABLE t RENAME TO other");
    check(&mut s);
    assert_eq!(
        text(&mut s, "SELECT pg_get_viewdef('q')"),
        " SELECT key AS q_id,\n    ( SELECT max(other_1.k) AS max\n           FROM s.other other_1\n          WHERE (other_1.key = other.key)) AS m\n   FROM other;"
    );
}

#[test]
fn routine_bodies_follow_renames() {
    let (_db, mut s) = database(TABLES);
    for sql in [
        "CREATE FUNCTION matched() RETURNS bigint LANGUAGE sql BEGIN ATOMIC \
         SELECT count(*) FROM t WHERE EXISTS (SELECT 1 FROM other WHERE other.id = t.id); END",
        "CREATE FUNCTION k_of(id int) RETURNS int LANGUAGE sql \
         RETURN (SELECT max(k) FROM other WHERE other.id = k_of.id)",
        "CREATE FUNCTION change() RETURNS bigint LANGUAGE sql BEGIN ATOMIC \
         INSERT INTO t(id, v) VALUES (9, 9); UPDATE t SET v = id, id = 10 WHERE id = 9; SELECT count(*) FROM t WHERE id = 10; END",
        "ALTER TABLE other RENAME COLUMN id TO key",
        "ALTER TABLE t RENAME COLUMN id TO key",
        "ALTER TABLE t RENAME TO u",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(ints(&mut s, "SELECT matched(), k_of(7), change()"), [[1, 1, 1]]);
    let body = text(&mut s, "SELECT pg_get_functiondef('k_of'::regproc)");
    assert!(body.ends_with("RETURN (SELECT max(other.k) AS max FROM other WHERE (other.key = k_of.id))\n"), "{body}");
}

#[test]
fn rules_do_not_reuse_the_names_of_the_changed_rows() {
    let (_db, mut s) = database(TABLES);
    for sql in [
        "CREATE TABLE log(id int)",
        "CREATE RULE r AS ON UPDATE TO t WHERE EXISTS (SELECT 1 FROM other WHERE id = new.id) \
         DO ALSO INSERT INTO log SELECT old.id FROM other x WHERE EXISTS (SELECT 1 FROM other old WHERE old.id = x.id)",
        "UPDATE t SET v = v + 1",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(ints(&mut s, "SELECT id FROM log"), [[7]]);
    let rule = text(&mut s, "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'r'");
    assert!(rule.contains("SELECT old.id\n") && rule.contains("FROM other old_1"), "{rule}");
}

/// The owner of a table may rename it although a definition over it names a schema closed to that role.
#[test]
fn renames_do_not_need_privileges_on_the_schemas_a_definition_names() {
    let (_db, mut s) = database(TABLES);
    for sql in [
        "CREATE SCHEMA hid",
        "ALTER TABLE other SET SCHEMA hid",
        "CREATE ROLE owner_role",
        "CREATE ROLE reader",
        "GRANT CREATE, USAGE ON SCHEMA public TO owner_role",
        "ALTER TABLE t OWNER TO owner_role",
        "GRANT SELECT ON t, hid.other TO reader",
        "CREATE VIEW q AS SELECT id FROM t WHERE EXISTS (SELECT 1 FROM hid.other WHERE other.id = t.id)",
        "CREATE POLICY p ON t USING (EXISTS (SELECT 1 FROM hid.other WHERE other.id = t.id))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE FUNCTION matched() RETURNS bigint LANGUAGE sql BEGIN ATOMIC \
         SELECT count(*) FROM t WHERE EXISTS (SELECT 1 FROM hid.other WHERE other.id = t.id); END",
        "SET ROLE owner_role",
        "ALTER TABLE t RENAME COLUMN id TO key",
        "ALTER TABLE t RENAME TO u",
        "RESET ROLE",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(ints(&mut s, "SELECT id, matched() FROM q"), [[7, 1]]);
    execute(&mut s, "SET ROLE reader");
    assert_eq!(ints(&mut s, "SELECT * FROM u"), [[7, 7]]);
}

/// `fixtures/bare-outer-names.pga` was written before nested queries qualified their references to the outermost
/// level: its text says `other.id = id` and `ORDER BY v`.
#[test]
fn definitions_stored_without_the_qualifier_are_read_as_they_were_meant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/bare-outer-names.pga"), &path).unwrap();
    for _ in 0..2 {
        let db = Database::open(&path, OpenOptions::default()).unwrap();
        let mut s = session(&db, "main");
        assert_eq!(ints(&mut s, "SELECT id FROM v"), [[7]]);
        assert_eq!(ints(&mut s, "SELECT * FROM sorted"), [[-1, 1], [-7, 7]]);
        let def = text(&mut s, "SELECT pg_get_viewdef('v')");
        assert!(def.contains("(other.id = t.id)"), "{def}");
        assert!(text(&mut s, "SELECT pg_get_viewdef('sorted')").ends_with("ORDER BY t.v;"));
        assert!(text(&mut s, "SELECT qual FROM pg_policies").contains("(other.id = t.id)"));
        // The name was free when the view was stored.
        execute(&mut s, "ALTER TABLE late ADD COLUMN IF NOT EXISTS id int");
        assert_eq!(ints(&mut s, "SELECT id FROM added"), [[7]]);
        execute(&mut s, "SET ROLE reader");
        assert_eq!(ints(&mut s, "SELECT id FROM t"), [[7]]);
        drop(s);
        db.close().unwrap();
    }
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "ALTER TABLE other RENAME COLUMN id TO key");
    execute(&mut s, "ALTER TABLE t RENAME COLUMN id TO key");
    assert_eq!(ints(&mut s, "SELECT id FROM v"), [[7]]);
    assert!(text(&mut s, "SELECT pg_get_viewdef('v')").contains("(other.key = t.key)"));
}
