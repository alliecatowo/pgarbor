//! Review findings of pull request 214: stored expressions read under another DateStyle, self-join elimination under a
//! collation, and a filter on GROUPING(). The values are PostgreSQL 18.6's.

mod support;

use pgarbor::{Database, OpenOptions};
use support::{execute, seen, session};

#[test]
fn stored_default_check_and_view_keep_their_values_under_another_datestyle_and_after_reopen() {
    // Written under SQL, DMY, the default 2025-01-02 is stored as that date, not as the text '02/01/2025' that the
    // session prints it in. Read under SQL, MDY it is still January 2, also after the file is closed and opened again.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stored.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    {
        let mut s = session(&db, "main");
        execute(
            &mut s,
            "SET datestyle = 'SQL, DMY';
            CREATE TABLE t (id int, d date DEFAULT '2025-01-02'::date, v date, CHECK (v > '2025-01-02'::date), c text);
            CREATE VIEW vw AS SELECT d, d + 1 AS nxt FROM t;
            CREATE INDEX ON t ((d > '2025-01-02'::date));
            SET datestyle = 'SQL, MDY';
            INSERT INTO t(id, v) VALUES (1, '2025-01-15')",
        );
        assert_eq!(seen(&mut s, "SELECT id || '|' || d FROM t"), "1|01/02/2025");
        assert_eq!(seen(&mut s, "SELECT d || '|' || nxt FROM vw"), "01/02/2025|01/03/2025");
        assert_eq!(
            seen(&mut s, "INSERT INTO t(id, v) VALUES (2, '2025-01-02')"),
            "23514 new row for relation \"t\" violates check constraint \"t_v_check\""
        );
    }
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET datestyle = 'SQL, MDY'");
    assert_eq!(seen(&mut s, "SELECT id || '|' || d FROM t ORDER BY id"), "1|01/02/2025");
    assert_eq!(seen(&mut s, "SELECT d || '|' || nxt FROM vw"), "01/02/2025|01/03/2025");
    execute(&mut s, "SET datestyle = 'SQL, DMY'");
    assert_eq!(seen(&mut s, "SELECT id || '|' || d FROM t ORDER BY id"), "1|02/01/2025");
}

#[test]
fn self_join_keeps_rows_that_a_case_insensitive_join_tells_apart_under_the_index_collation() {
    // The unique index compares k under "C", where 'X' and 'x' are different keys, so both rows of b with id 1 and
    // k = 'x' under "C" stay. The join equates a.k and b.k under ci, which calls them equal: a is not the same row.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
        CREATE TABLE sj (id int, k text COLLATE ci);
        CREATE UNIQUE INDEX sj_idx ON sj (id, k COLLATE \"C\");
        INSERT INTO sj VALUES (1, 'X'), (1, 'x')",
    );
    assert_eq!(
        seen(&mut s, "SELECT count(*) FROM sj a JOIN sj b ON a.id = b.id AND a.k = b.k AND b.k = 'x' COLLATE \"C\""),
        "2"
    );
}

#[test]
fn a_filter_on_grouping_in_a_plain_group_by_is_applied_above_the_aggregate() {
    // GROUPING(a) is 0 for every row of a plain GROUP BY, so the filter keeps both groups. It is evaluated by the
    // aggregate, so it cannot move below it.
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE gt (a int, b int); INSERT INTO gt VALUES (1, 1), (1, 2), (2, 3)");
    assert_eq!(seen(&mut s, "SELECT * FROM (SELECT a, GROUPING(a) AS g FROM gt GROUP BY a) s WHERE g = 0 ORDER BY a"), "1|0; 2|0");
}
