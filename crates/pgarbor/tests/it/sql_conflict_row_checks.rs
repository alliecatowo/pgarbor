//! The order of the checks on a row that `INSERT` or `UPDATE` writes. Expected results are PostgreSQL
//! 18.6's.
use pgarbor::Database;
use crate::support::{execute, rows, session};

#[test]
fn a_row_must_be_valid_before_its_conflict_is_looked_for() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m(id int PRIMARY KEY, v int CHECK (v < 1000), w int NOT NULL DEFAULT 0)");
    execute(&mut s, "INSERT INTO m VALUES (1, 1), (2, 2)");
    for (sql, code) in [
        ("INSERT INTO m VALUES (1, 2000) ON CONFLICT DO NOTHING", "23514"),
        ("INSERT INTO m VALUES (1, 20, NULL) ON CONFLICT DO NOTHING", "23502"),
        ("INSERT INTO m VALUES (1, 2000) ON CONFLICT (id) DO UPDATE SET v = 5", "23514"),
        ("INSERT INTO m VALUES (1, 20, NULL) ON CONFLICT (id) DO UPDATE SET v = 5", "23502"),
        ("INSERT INTO m VALUES (1, 3), (1, 2000) ON CONFLICT (id) DO UPDATE SET v = excluded.v", "23514"),
        ("INSERT INTO m VALUES (1, 3), (1, 4) ON CONFLICT (id) DO UPDATE SET v = excluded.v", "21000"),
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(), code, "{sql}");
    }
    execute(&mut s, "INSERT INTO m VALUES (1, 20) ON CONFLICT DO NOTHING");
    assert_eq!(rows(&mut s, "SELECT FROM m WHERE (id, v) IN ((1, 1), (2, 2))").len(), 2);
}

#[test]
fn a_view_check_option_sees_only_rows_that_were_stored() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE m(id int PRIMARY KEY, v int); INSERT INTO m VALUES (1, 1), (2, 2)");
    execute(&mut s, "CREATE VIEW mv AS SELECT * FROM m WHERE v < 100 WITH CHECK OPTION");
    for (sql, code) in [
        ("INSERT INTO mv VALUES (1, 500)", "23505"),
        ("INSERT INTO mv VALUES (9, 500)", "44000"),
        ("INSERT INTO mv VALUES (9, 500) ON CONFLICT DO NOTHING", "44000"),
        ("UPDATE mv SET v = 500, id = 2 WHERE id = 1", "23505"),
        ("UPDATE mv SET v = 500 WHERE id = 1", "44000"),
    ] {
        assert_eq!(s.simple_query(sql).expect_err(sql).sqlstate.code(), code, "{sql}");
    }
    execute(&mut s, "INSERT INTO mv VALUES (1, 500) ON CONFLICT DO NOTHING");
    assert_eq!(rows(&mut s, "SELECT FROM m").len(), 2);
}
