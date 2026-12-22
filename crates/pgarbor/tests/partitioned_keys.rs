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

#[test]
fn adopting_a_partitioned_index_keeps_its_existing_leaf_index() {
    use pgarbor_types::Datum;
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p (x int, y int) PARTITION BY LIST(x)");
    execute(&mut s, "CREATE TABLE m PARTITION OF p FOR VALUES IN (1) PARTITION BY LIST(y)");
    execute(&mut s, "CREATE TABLE c PARTITION OF m FOR VALUES IN (2)");
    execute(&mut s, "CREATE INDEX ON m (x)");
    execute(&mut s, "CREATE INDEX ON p (x)");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_index WHERE indrelid = 'c'::regclass"), vec![vec![Datum::Int8(1)]]);
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_class WHERE relkind = 'I' AND relname IN ('p_x_idx', 'm_x_idx') AND relfilenode = 0 AND relpages = 0"), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn unique_partition_index_must_use_the_partition_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(x text COLLATE \"C\") PARTITION BY LIST(x)");
    fails(&mut s, "CREATE UNIQUE INDEX ON p(x COLLATE \"POSIX\")", "0A000", "unique constraint on partitioned table must include all partitioning columns");
    execute(&mut s, "CREATE UNIQUE INDEX ON p(x COLLATE \"C\")");
}

#[test]
fn root_index_adopts_existing_leaf_with_different_sort_order() {
    use pgarbor_types::Datum;
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE p(a int) PARTITION BY LIST(a)");
    execute(&mut s, "CREATE TABLE c PARTITION OF p FOR VALUES IN(1)");
    execute(&mut s, "CREATE INDEX child_idx ON c(a DESC NULLS LAST)");
    execute(&mut s, "CREATE INDEX root_idx ON p(a ASC NULLS FIRST)");
    assert_eq!(rows(&mut s,"SELECT count(*) FROM pg_index WHERE indrelid='c'::regclass"),vec![vec![Datum::Int8(1)]]);
}

#[test]
fn routed_upsert_updates_columns_by_name_in_a_reordered_leaf() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE p (gone int, id int, a text, b text) PARTITION BY RANGE (id)",
        "ALTER TABLE p DROP COLUMN gone",
        // The partition has no dropped slot, so its column numbers differ from the parent's.
        "CREATE TABLE l PARTITION OF p FOR VALUES FROM (0) TO (100)",
        "CREATE UNIQUE INDEX ON p (id)",
        "INSERT INTO p VALUES (1, 'a', 'b')",
    ] {
        execute(&mut s, sql);
    }
    let row = |a: &str, b: &str| vec![vec![pgarbor_types::Datum::Int4(1), pgarbor_types::Datum::Text(a.into()), pgarbor_types::Datum::Text(b.into())]];
    assert_eq!(rows(&mut s, "INSERT INTO p VALUES (1, 'A', 'B') ON CONFLICT (id) DO UPDATE SET a = EXCLUDED.a RETURNING *"), row("A", "b"));
    assert_eq!(
        rows(&mut s, 
            "INSERT INTO p VALUES (1, 'A2', 'B2') ON CONFLICT (id) DO UPDATE SET b = p.a || EXCLUDED.b \
             WHERE p.b = 'b' AND EXCLUDED.a = 'A2' RETURNING *"
        ),
        row("A", "AB2")
    );
    assert_eq!(rows(&mut s, "SELECT id, a, b FROM l"), row("A", "AB2"));
}
