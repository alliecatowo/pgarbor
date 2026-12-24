//! Writes and locks through a view over `ONLY` a table stay in that table. The values are PostgreSQL 18.6's.

use crate::support::{execute, seen, session};
use pgarbor::Database;

const PARENT_AND_CHILD: &str = "SELECT tableoid::regclass::text, a, b FROM par ORDER BY 1 DESC, 2";

#[test]
fn writes_through_a_view_over_only_leave_child_tables_alone() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE par(a int, b text); CREATE TABLE chi() INHERITS (par);
         INSERT INTO par VALUES (1,'parent'), (2,'parent'), (3,'parent'), (7,'parent');
         INSERT INTO chi VALUES (1,'child'), (2,'child'), (3,'child');
         CREATE VIEW vo AS SELECT a, b FROM ONLY par; CREATE VIEW vv AS SELECT a, b FROM vo;
         CREATE VIEW va AS SELECT a, b FROM par",
    );
    for (sql, want) in [
        ("UPDATE vo SET b = 'u' WHERE a = 1 RETURNING a", "1"),
        ("UPDATE vv SET b = 'uu' WHERE a = 1 RETURNING a", "1"),
        // A view over the plain table writes its children, whatever the statement says of the view.
        ("UPDATE va SET b = 'all' WHERE a = 2 RETURNING a", "2; 2"),
        ("DELETE FROM vo WHERE a = 1 RETURNING a", "1"),
        ("DELETE FROM vv WHERE a = 2 RETURNING a", "2"),
        (
            "MERGE INTO vo USING (VALUES (3,'m'), (4,'new')) s(a, b) ON vo.a = s.a \
             WHEN MATCHED THEN UPDATE SET b = s.b WHEN NOT MATCHED BY SOURCE THEN DELETE \
             WHEN NOT MATCHED THEN INSERT VALUES (s.a, s.b) RETURNING merge_action()",
            "UPDATE; DELETE; INSERT",
        ),
        ("MERGE INTO vv USING (VALUES (4)) s(a) ON vv.a = s.a WHEN MATCHED THEN DELETE RETURNING vv.a", "4"),
    ] {
        let got = seen(&mut s, sql);
        let mut got: Vec<&str> = got.split("; ").collect();
        let mut want: Vec<&str> = want.split("; ").collect();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want, "{sql}");
    }
    assert_eq!(seen(&mut s, PARENT_AND_CHILD), "par|3|m; chi|1|child; chi|2|all; chi|3|child");

    execute(
        &mut s,
        "CREATE TABLE u(a int PRIMARY KEY, b text); CREATE TABLE uc() INHERITS (u);
         INSERT INTO u VALUES (1,'parent'); INSERT INTO uc VALUES (1,'child');
         CREATE VIEW uo AS SELECT a, b FROM ONLY u;
         INSERT INTO uo VALUES (1,'x') ON CONFLICT (a) DO UPDATE SET b = 'conf'",
    );
    assert_eq!(seen(&mut s, "SELECT tableoid::regclass::text, b FROM u ORDER BY 1"), "u|conf; uc|child");

    // ONLY a partitioned table holds no rows.
    execute(
        &mut s,
        "CREATE TABLE pt(a int) PARTITION BY LIST (a); CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1);
         INSERT INTO pt VALUES (1); CREATE VIEW po AS SELECT a FROM ONLY pt",
    );
    for sql in ["SELECT a FROM po", "UPDATE po SET a = 1 RETURNING a", "DELETE FROM po RETURNING a"] {
        assert_eq!(seen(&mut s, sql), "", "{sql}");
    }
    assert_eq!(seen(&mut s, "SELECT a FROM pt"), "1");
}

#[test]
fn triggers_rules_and_row_locks_of_a_view_over_only_see_the_parent_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE log(a int);
         CREATE TABLE g(a int); CREATE TABLE gc() INHERITS (g); INSERT INTO g VALUES (1); INSERT INTO gc VALUES (1);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN INSERT INTO log VALUES (old.a); RETURN old; END$$;
         CREATE TRIGGER d BEFORE DELETE ON g FOR EACH ROW EXECUTE FUNCTION note();
         CREATE VIEW go AS SELECT a FROM ONLY g; DELETE FROM go",
    );
    assert_eq!(seen(&mut s, "SELECT tableoid::regclass::text FROM g"), "gc");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM log"), "1");
    execute(
        &mut s,
        "TRUNCATE log; CREATE TABLE h(a int); CREATE TABLE hc() INHERITS (h);
         INSERT INTO h VALUES (1); INSERT INTO hc VALUES (1);
         CREATE RULE r AS ON DELETE TO h DO ALSO INSERT INTO log VALUES (old.a);
         CREATE VIEW ho AS SELECT a FROM ONLY h; DELETE FROM ho",
    );
    assert_eq!(seen(&mut s, "SELECT tableoid::regclass::text FROM h"), "hc");
    assert_eq!(seen(&mut s, "SELECT count(*) FROM log"), "1");

    execute(&mut s, "INSERT INTO h VALUES (5); INSERT INTO hc VALUES (5)");
    execute(&mut s, "BEGIN");
    assert_eq!(seen(&mut s, "SELECT a FROM ho FOR UPDATE"), "5");
    let mut other = session(&db, "main");
    assert_eq!(seen(&mut other, "SELECT a FROM hc WHERE a = 5 FOR UPDATE NOWAIT"), "5");
    let held = seen(&mut other, "SELECT a FROM ONLY h WHERE a = 5 FOR UPDATE NOWAIT");
    assert!(held.starts_with("55P03"), "{held}");
    execute(&mut s, "COMMIT");
}
