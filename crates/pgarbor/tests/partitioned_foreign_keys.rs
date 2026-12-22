//! Foreign keys declared on, or referencing, partitioned tables are enforced through the
//! partitions, with PostgreSQL 18.6's constraint and relation names.
mod support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{sql}");
}

#[test]
fn referencing_partitioned_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE r(a int PRIMARY KEY)");
    execute(s, "CREATE TABLE p(b int, a int) PARTITION BY RANGE (b)");
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    execute(s, "INSERT INTO p VALUES (1, 2)");
    fails(
        s,
        "ALTER TABLE p ADD FOREIGN KEY (a) REFERENCES r",
        "23503",
        "insert or update on table \"p1\" violates foreign key constraint \"p_a_fkey\"",
    );
    fails(
        s,
        "ALTER TABLE ONLY p ADD FOREIGN KEY (a) REFERENCES r",
        "42809",
        "cannot use ONLY for foreign key on partitioned table \"p\" referencing relation \"r\"",
    );
    execute(s, "INSERT INTO r VALUES (2)");
    execute(s, "ALTER TABLE p ADD FOREIGN KEY (a) REFERENCES r");
    fails(
        s,
        "INSERT INTO p VALUES (1, 3)",
        "23503",
        "insert or update on table \"p1\" violates foreign key constraint \"p_a_fkey\"",
    );
    fails(
        s,
        "DELETE FROM r",
        "23503",
        "update or delete on table \"r\" violates foreign key constraint \"p_a_fkey\" on table \"p\"",
    );
}

#[test]
fn referenced_partitioned_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE q(a int PRIMARY KEY) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE c(x int REFERENCES q)");
    fails(
        s,
        "INSERT INTO c VALUES (5)",
        "23503",
        "insert or update on table \"c\" violates foreign key constraint \"c_x_fkey\"",
    );
    execute(s, "INSERT INTO q VALUES (5)");
    execute(s, "INSERT INTO c VALUES (5)");
    for sql in ["DELETE FROM q", "DELETE FROM q1", "UPDATE q SET a = 6"] {
        fails(
            s,
            sql,
            "23503",
            "update or delete on table \"q1\" violates foreign key constraint \"c_x_fkey_1\" on table \"c\"",
        );
    }
}

#[test]
fn referential_actions_move_rows_between_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE k(id int PRIMARY KEY)");
    execute(s, "CREATE TABLE r(n int, k int DEFAULT 3 REFERENCES k ON UPDATE CASCADE ON DELETE SET DEFAULT) PARTITION BY RANGE (k)");
    execute(s, "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE r2 PARTITION OF r FOR VALUES FROM (10) TO (20)");
    execute(s, "INSERT INTO k VALUES (1), (3)");
    execute(s, "INSERT INTO r VALUES (100, 1)");
    let placed = "SELECT tableoid::regclass::text, k FROM r";
    execute(s, "UPDATE k SET id = 15 WHERE id = 1");
    assert_eq!(rows(s, placed), [[Datum::Text("r2".into()), Datum::Int4(15)]]);
    execute(s, "DELETE FROM k WHERE id = 15");
    assert_eq!(rows(s, placed), [[Datum::Text("r1".into()), Datum::Int4(3)]]);
    fails(s, "UPDATE k SET id = 50", "23514", "no partition of relation \"r\" found for row");
}

#[test]
fn in_place_cascade_recomputes_generated_columns_of_the_partition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE k(id int PRIMARY KEY)");
    execute(s, "CREATE TABLE r(k int REFERENCES k ON UPDATE CASCADE, g int GENERATED ALWAYS AS (k * 10) STORED) PARTITION BY RANGE (k)");
    execute(s, "CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE INDEX ON r(g)");
    execute(s, "INSERT INTO k VALUES (1)");
    execute(s, "INSERT INTO r VALUES (1)");
    execute(s, "UPDATE k SET id = 2");
    execute(s, "SET enable_seqscan = off");
    let found = "SELECT k, g FROM r WHERE g = 20";
    assert_eq!(rows(s, found), [[Datum::Int4(2), Datum::Int4(20)]]);
    // The same index maintenance for an UPDATE through the partitioned table.
    execute(s, "INSERT INTO k VALUES (3)");
    execute(s, "UPDATE r SET k = 3");
    assert_eq!(rows(s, "SELECT k, g FROM r WHERE g = 30"), [[Datum::Int4(3), Datum::Int4(30)]]);
}
