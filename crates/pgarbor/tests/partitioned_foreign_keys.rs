//! Foreign keys declared on, or referencing, partitioned tables are enforced through the
//! partitions, with PostgreSQL 18.6's constraint and relation names.
mod support;
use pgarbor::{Database, Datum, Session};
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

/// Partitions carry a `pg_constraint` row derived from the partitioned table's key, which cannot
/// be altered or dropped by itself and becomes the partition's own key on DETACH.
#[test]
fn partitions_hold_derived_constraints() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE r(a int PRIMARY KEY)");
    execute(s, "CREATE TABLE p(a int, CONSTRAINT fk FOREIGN KEY (a) REFERENCES r) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE c PARTITION OF p FOR VALUES FROM (0) TO (10)");
    fails(s, "ALTER TABLE c ALTER CONSTRAINT fk DEFERRABLE", "55000", "cannot alter constraint \"fk\" on relation \"c\"");
    fails(s, "ALTER TABLE c DROP CONSTRAINT fk", "42P16", "cannot drop inherited constraint \"fk\" of relation \"c\"");
    execute(s, "ALTER TABLE p DETACH PARTITION c");
    fails(s, "INSERT INTO c VALUES (1)", "23503", "insert or update on table \"c\" violates foreign key constraint \"fk\"");
    execute(s, "ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10)");
    execute(s, "ALTER TABLE p DROP CONSTRAINT fk");
    execute(s, "INSERT INTO c VALUES (1)");
}

#[test]
fn detaching_a_referenced_partition_checks_references() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(a int PRIMARY KEY) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE c PARTITION OF p FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE c2 PARTITION OF p FOR VALUES FROM (10) TO (20)");
    execute(s, "CREATE TABLE f(a int REFERENCES p)");
    execute(s, "INSERT INTO p VALUES (1), (11)");
    execute(s, "INSERT INTO f VALUES (1)");
    fails(s, "ALTER TABLE p DETACH PARTITION c", "23503", "removing partition \"c\" violates foreign key constraint \"f_a_fkey_1\"");
    execute(s, "ALTER TABLE p DETACH PARTITION c2");
}

#[test]
fn actions_cascade_between_partitioned_tables() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE q(a int PRIMARY KEY) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20)");
    execute(
        s,
        "CREATE TABLE c(b int, x int REFERENCES q ON DELETE CASCADE ON UPDATE CASCADE) PARTITION BY RANGE (b)",
    );
    execute(s, "CREATE TABLE c1 PARTITION OF c FOR VALUES FROM (0) TO (10)");
    execute(s, "INSERT INTO q VALUES (1), (2)");
    execute(s, "INSERT INTO c VALUES (1, 1), (2, 2)");
    let pair = |b, x| vec![Datum::Int4(b), Datum::Int4(x)];
    // The referenced row moves from q1 to q2 and its referencing row follows the new key.
    execute(s, "UPDATE q SET a = 15 WHERE a = 1");
    assert_eq!(rows(s, "SELECT b, x FROM c ORDER BY b"), vec![pair(1, 15), pair(2, 2)]);
    execute(s, "DELETE FROM q1");
    assert_eq!(rows(s, "SELECT b, x FROM c ORDER BY b"), vec![pair(1, 15)]);
    execute(s, "DELETE FROM q");
    assert!(rows(s, "SELECT b, x FROM c").is_empty());
}
