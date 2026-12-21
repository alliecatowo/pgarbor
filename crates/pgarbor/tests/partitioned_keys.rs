//! PRIMARY KEY / UNIQUE of partitioned tables are enforced by an index on every partition.
mod support;
use pgarbor::{Database, Session};
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{sql}");
}

#[test]
fn keys_of_partitioned_tables_reach_old_and_new_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(id int, v text) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    fails(s, "ALTER TABLE p ADD UNIQUE (v)", "0A000", "unique constraint on partitioned table must include all partitioning columns");
    execute(s, "ALTER TABLE p ADD PRIMARY KEY (id)");
    execute(s, "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (30) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE p21 PARTITION OF p2 FOR VALUES FROM (10) TO (30)");
    execute(s, "INSERT INTO p VALUES (1, 'a'), (11, 'b')");
    for (id, index) in [(1, "p1_pkey"), (11, "p21_pkey")] {
        let message = format!("duplicate key value violates unique constraint \"{index}\"");
        fails(s, &format!("INSERT INTO p VALUES ({id}, 'x')"), "23505", &message);
    }
    execute(s, "INSERT INTO p VALUES (11, 'c') ON CONFLICT (id) DO UPDATE SET v = excluded.v");
    execute(s, "INSERT INTO p VALUES (1, 'z') ON CONFLICT ON CONSTRAINT p_pkey DO NOTHING");
    assert_eq!(rows(s, "SELECT id FROM p WHERE v IN ('a', 'c')").len(), 2);
    fails(s, "DROP INDEX p21_pkey", "2BP01", "cannot drop index p21_pkey because index p2_pkey requires it");
    fails(s, "DROP INDEX CONCURRENTLY p_pkey", "0A000", "cannot drop partitioned index \"p_pkey\" concurrently");
    execute(s, "ALTER TABLE p DROP CONSTRAINT p_pkey");
    execute(s, "INSERT INTO p VALUES (1, 'again'), (11, 'again')");
    fails(s, "CREATE UNIQUE INDEX ON p (id)", "23505", "could not create unique index \"p1_id_idx\"");
}
