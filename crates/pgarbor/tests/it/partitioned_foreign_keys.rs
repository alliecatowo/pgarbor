//! Foreign keys declared on, or referencing, partitioned tables are enforced through the
//! partitions, with PostgreSQL 18.6's constraint and relation names.
use crate::support;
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
fn set_default_uses_the_default_of_the_declared_table() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE k(id int PRIMARY KEY)");
    execute(s, "CREATE TABLE r(gone int, n int, k int DEFAULT 2 REFERENCES k ON DELETE SET DEFAULT ON UPDATE SET DEFAULT) PARTITION BY LIST (n)");
    // Partitions made after this number their columns differently from the parent.
    execute(s, "ALTER TABLE r DROP COLUMN gone");
    execute(s, "CREATE TABLE r1 PARTITION OF r(k DEFAULT 3) FOR VALUES IN (1)");
    execute(s, "CREATE TABLE r2 PARTITION OF r(k DEFAULT 4) FOR VALUES IN (2)");
    execute(s, "INSERT INTO k VALUES (1), (2), (3), (4), (5)");
    execute(s, "INSERT INTO r VALUES (1, 1), (2, 1)");
    let set = [[Datum::Int4(1), Datum::Int4(2)], [Datum::Int4(2), Datum::Int4(2)]];
    let all = "SELECT n, k FROM r ORDER BY n";
    execute(s, "DELETE FROM k WHERE id = 1");
    assert_eq!(rows(s, all), set);
    execute(s, "UPDATE r SET k = 5");
    execute(s, "UPDATE k SET id = 6 WHERE id = 5");
    assert_eq!(rows(s, all), set);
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

#[test]
fn moving_a_referenced_row_is_an_update_to_its_foreign_keys() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE m(id int PRIMARY KEY, x int) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE mm PARTITION OF m FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (id)");
    execute(s, "CREATE TABLE mm1 PARTITION OF mm FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE mm2 PARTITION OF mm FOR VALUES FROM (10) TO (20)");
    execute(s, "CREATE TABLE m2 PARTITION OF m FOR VALUES FROM (100) TO (200)");
    execute(s, "CREATE TABLE c(r int REFERENCES m ON UPDATE CASCADE ON DELETE CASCADE)");
    execute(s, "INSERT INTO m VALUES (1, 0)");
    execute(s, "INSERT INTO c VALUES (1)");
    for (sql, key) in [("UPDATE m SET id = 102", 102), ("UPDATE m SET id = 2", 2), ("UPDATE mm SET id = 11", 11)] {
        execute(s, sql);
        assert_eq!(rows(s, "SELECT r FROM c"), [[Datum::Int4(key)]], "{sql}");
    }
    execute(s, "CREATE TABLE n(r int REFERENCES m)");
    execute(s, "INSERT INTO n VALUES (11)");
    fails(
        s,
        "UPDATE m SET id = 102",
        "23503",
        "update or delete on table \"m\" violates foreign key constraint \"n_r_fkey\" on table \"n\"",
    );
    execute(s, "DROP TABLE n");
    // A key declared between the statement's table and the source partition refuses the move.
    execute(s, "CREATE TABLE d(r int REFERENCES mm ON DELETE CASCADE)");
    execute(s, "INSERT INTO d VALUES (11)");
    fails(
        s,
        "UPDATE m SET id = 102",
        "0A000",
        "cannot move tuple across partitions when a non-root ancestor of the source partition is directly referenced in a foreign key",
    );
    assert_eq!(rows(s, "SELECT r FROM d"), [[Datum::Int4(11)]]);
    // A key declared on the source partition itself sees the row leave.
    execute(s, "DROP TABLE d");
    execute(s, "CREATE TABLE leaf(r int REFERENCES mm2 ON UPDATE CASCADE ON DELETE CASCADE)");
    execute(s, "INSERT INTO leaf VALUES (11)");
    execute(s, "UPDATE mm SET id = 3");
    assert!(rows(s, "SELECT r FROM leaf").is_empty());
    assert_eq!(rows(s, "SELECT r FROM c"), [[Datum::Int4(3)]]);
}

#[test]
fn actions_on_a_partitioned_table_without_partitions_fire_statement_triggers() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE log(m text)");
    execute(s, "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS
        $$BEGIN INSERT INTO log VALUES (TG_NAME || ' ' || TG_OP); RETURN NULL; END$$");
    for action in ["CASCADE", "SET NULL", "SET DEFAULT", "RESTRICT", "NO ACTION"] {
        execute(s, "CREATE TABLE r(a int PRIMARY KEY)");
        execute(s, &format!(
            "CREATE TABLE p(a int REFERENCES r ON DELETE {action} ON UPDATE {action}) PARTITION BY LIST (a)"
        ));
        // A partitioned partition stores nothing either.
        execute(s, "CREATE TABLE p1 PARTITION OF p DEFAULT PARTITION BY LIST (a)");
        execute(s, "CREATE TRIGGER bd BEFORE DELETE ON p FOR EACH STATEMENT EXECUTE FUNCTION f();
            CREATE TRIGGER ad AFTER DELETE ON p FOR EACH STATEMENT EXECUTE FUNCTION f();
            CREATE TRIGGER au AFTER UPDATE ON p FOR EACH STATEMENT EXECUTE FUNCTION f();
            INSERT INTO r VALUES (1), (2); DELETE FROM r WHERE a = 1; UPDATE r SET a = 3");
        let expected: &[&str] = match action {
            "CASCADE" => &["bd DELETE", "ad DELETE", "au UPDATE"],
            "SET NULL" | "SET DEFAULT" => &["au UPDATE", "au UPDATE"],
            _ => &[],
        };
        let expected: Vec<_> = expected.iter().map(|m| vec![Datum::text(*m)]).collect();
        assert_eq!(rows(s, "SELECT m FROM log"), expected, "{action}");
        execute(s, "DELETE FROM log; DROP TABLE p, r");
    }
}

#[test]
fn detaching_a_partition_ignores_rows_that_referenced_nothing() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(a int PRIMARY KEY) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE c PARTITION OF p FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE c1 PARTITION OF c FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE c2 PARTITION OF p FOR VALUES FROM (10) TO (20)");
    execute(s, "CREATE TABLE f(a int) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE f1 PARTITION OF f DEFAULT");
    execute(s, "INSERT INTO p VALUES (1), (11)");
    execute(s, "INSERT INTO f VALUES (1), (50), (NULL)");
    execute(s, "CREATE TABLE g(a int)");
    execute(s, "INSERT INTO g VALUES (1), (50)");
    execute(s, "ALTER TABLE g ADD CONSTRAINT g_fk FOREIGN KEY (a) REFERENCES p NOT VALID");
    // 50 has no referenced row in any partition, so only the reference to 1 blocks a detach.
    execute(s, "ALTER TABLE p DETACH PARTITION c2");
    fails(s, "ALTER TABLE p DETACH PARTITION c", "23503", "removing partition \"c\" violates foreign key constraint \"g_fk_1\"");
}

#[test]
fn detach_checks_the_foreign_keys_that_leave_with_the_partition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    let refused = |name: &str| format!("removing partition \"c1\" violates foreign key constraint \"{name}\"");
    // The partition's own key to its parent.
    execute(s, "CREATE TABLE p(id int PRIMARY KEY, ref int) PARTITION BY LIST (id);
        CREATE TABLE c1 PARTITION OF p FOR VALUES IN (1, 2);
        ALTER TABLE c1 ADD CONSTRAINT c1_fk FOREIGN KEY (ref) REFERENCES p;
        INSERT INTO p VALUES (1, 2), (2, NULL)");
    fails(s, "ALTER TABLE p DETACH PARTITION c1", "23503", &refused("c1_fk_1"));
    execute(s, "UPDATE p SET ref = NULL; ALTER TABLE p DETACH PARTITION c1; DROP TABLE c1, p");
    // The partition's copy of its parent's key.
    execute(s, "CREATE TABLE p(id int PRIMARY KEY, ref int REFERENCES p) PARTITION BY LIST (id);
        CREATE TABLE c1 PARTITION OF p FOR VALUES IN (1, 2);
        INSERT INTO p VALUES (1, 2), (2, NULL)");
    fails(s, "ALTER TABLE p DETACH PARTITION c1", "23503", &refused("p_ref_fkey_1"));
    execute(s, "UPDATE p SET ref = NULL; ALTER TABLE p DETACH PARTITION c1");
}

#[test]
fn detach_looks_for_departed_keys_in_a_complete_index() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    // The partial index matches the key columns and is older than the index of the constraint.
    execute(s, "CREATE TABLE p(id int UNIQUE) PARTITION BY LIST (id);
        CREATE TABLE c1(id int);
        CREATE UNIQUE INDEX aaa ON c1 (id) WHERE id > 1;
        ALTER TABLE p ATTACH PARTITION c1 FOR VALUES IN (1, 2);
        CREATE TABLE r(id int REFERENCES p (id));
        INSERT INTO p VALUES (1); INSERT INTO r VALUES (1)");
    fails(s, "ALTER TABLE p DETACH PARTITION c1", "23503", "removing partition \"c1\" violates foreign key constraint \"r_id_fkey_1\"");
}

#[test]
fn attach_reuses_the_constraints_derived_from_an_adopted_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE r(a int PRIMARY KEY);
        CREATE TABLE p(a int REFERENCES r, b int) PARTITION BY LIST (b);
        CREATE TABLE c1(a int, b int, CONSTRAINT own FOREIGN KEY (a) REFERENCES r) PARTITION BY LIST (b);
        CREATE TABLE c11 PARTITION OF c1 FOR VALUES IN (1);
        ALTER TABLE p ATTACH PARTITION c1 FOR VALUES IN (1)");
    let row = |name: &str, table: &str| vec![Datum::text(name), Datum::text(table)];
    assert_eq!(
        rows(s, "SELECT conname::text, conrelid::regclass::text FROM pg_constraint
            WHERE contype = 'f' ORDER BY 2"),
        vec![row("own", "c1"), row("own", "c11"), row("p_a_fkey", "p")]
    );
}

#[test]
fn detach_follows_a_key_derived_through_an_intermediate_partition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE r(id int PRIMARY KEY, ref int REFERENCES r) PARTITION BY RANGE (id);
        CREATE TABLE m PARTITION OF r FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (id);
        CREATE TABLE l PARTITION OF m FOR VALUES FROM (0) TO (10);
        INSERT INTO r VALUES (1, NULL), (2, 1)");
    let detach = "ALTER TABLE m DETACH PARTITION l";
    let err = s.simple_query(detach).expect_err(detach);
    assert_eq!(
        (err.sqlstate.code(), err.message.as_str(), err.detail.as_deref()),
        ("23503", "removing partition \"l\" violates foreign key constraint \"r_ref_fkey_1_1\"",
         Some("Key (ref)=(1) is still referenced from table \"r\"."))
    );
    execute(s, "UPDATE r SET ref = NULL; ALTER TABLE m DETACH PARTITION l");
}

#[test]
fn truncate_follows_keys_through_partitions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(a int PRIMARY KEY) PARTITION BY RANGE (a)");
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)");
    execute(s, "CREATE TABLE c(a int REFERENCES p)");
    fails(s, "TRUNCATE p1", "0A000", "cannot truncate a table referenced in a foreign key constraint");
    execute(s, "TRUNCATE p1 CASCADE");
}

#[test]
fn a_key_is_added_to_a_table_partitioned_over_several_levels() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE r(id int PRIMARY KEY) PARTITION BY RANGE (id);
        CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (20);
        CREATE TABLE p(id int PRIMARY KEY, up int, ref int) PARTITION BY RANGE (id);
        CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (id);
        CREATE TABLE p21 PARTITION OF p2 FOR VALUES FROM (10) TO (20);
        INSERT INTO r VALUES (1);
        INSERT INTO p VALUES (11, 11, 1), (12, 19, 5)");
    let refused = |name: &str| format!("insert or update on table \"p21\" violates foreign key constraint \"{name}\"");
    fails(s, "ALTER TABLE p ADD CONSTRAINT f FOREIGN KEY (ref) REFERENCES r", "23503", &refused("f"));
    fails(s, "ALTER TABLE p ADD CONSTRAINT self FOREIGN KEY (up) REFERENCES p", "23503", &refused("self"));
    execute(s, "UPDATE p SET up = 11, ref = 1;
        ALTER TABLE p ADD CONSTRAINT f FOREIGN KEY (ref) REFERENCES r;
        ALTER TABLE p ADD CONSTRAINT self FOREIGN KEY (up) REFERENCES p");
}

#[test]
fn detach_checks_a_partitioned_tables_key_on_the_departing_partition() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE c(id int PRIMARY KEY) PARTITION BY RANGE (id);
        CREATE TABLE c1 PARTITION OF c FOR VALUES FROM (0) TO (10);
        CREATE TABLE b(x int) PARTITION BY RANGE (x);
        CREATE TABLE b0 PARTITION OF b FOR VALUES FROM (0) TO (100) PARTITION BY RANGE (x);
        CREATE TABLE b00 PARTITION OF b0 FOR VALUES FROM (0) TO (100);
        ALTER TABLE b ADD CONSTRAINT fk FOREIGN KEY (x) REFERENCES c1;
        INSERT INTO c VALUES (1);
        INSERT INTO b VALUES (1)");
    let refused = "removing partition \"c1\" violates foreign key constraint \"fk\"";
    for sql in ["ALTER TABLE c DETACH PARTITION c1", "ALTER TABLE c DETACH PARTITION c1 CONCURRENTLY"] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("23503", refused), "{sql}");
        assert_eq!(err.detail.as_deref(), Some("Key (x)=(1) is still referenced from table \"b0\"."), "{sql}");
    }
    execute(s, "DELETE FROM b; ALTER TABLE c DETACH PARTITION c1");
}

#[test]
fn referenced_partitions_have_their_own_rows_and_triggers() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE pk(a int PRIMARY KEY) PARTITION BY RANGE (a);
        CREATE TABLE pk1 PARTITION OF pk FOR VALUES FROM (0) TO (10);
        CREATE TABLE pk2 PARTITION OF pk FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (a);
        CREATE TABLE pk21 PARTITION OF pk2 FOR VALUES FROM (10) TO (20);
        CREATE TABLE fk(a int REFERENCES pk ON DELETE RESTRICT);
        CREATE TABLE pk3 PARTITION OF pk FOR VALUES FROM (20) TO (30);
        INSERT INTO pk VALUES (1), (11); INSERT INTO fk VALUES (11)");
    let row = |name: &str, table: &str, triggers: &str| vec![Datum::text(name), Datum::text(table), Datum::text(triggers)];
    let listed = "SELECT conname::text, confrelid::regclass::text,
            (SELECT count(*) FROM pg_trigger t WHERE t.tgconstraint = c.oid AND t.tgisinternal)::text
        FROM pg_constraint c WHERE contype = 'f' ORDER BY conname";
    assert_eq!(
        rows(s, listed),
        vec![
            row("fk_a_fkey", "pk", "4"),
            row("fk_a_fkey_1", "pk1", "2"),
            row("fk_a_fkey_2", "pk2", "2"),
            row("fk_a_fkey_3", "pk21", "2"),
            row("fk_a_fkey_4", "pk3", "2"),
        ]
    );
    fails(
        s,
        "DELETE FROM pk WHERE a = 11",
        "23001",
        "update or delete on table \"pk21\" violates RESTRICT setting of foreign key constraint \"fk_a_fkey_3\" on table \"fk\"",
    );
    execute(s, "DELETE FROM fk; ALTER TABLE pk DETACH PARTITION pk2");
    assert_eq!(rows(s, listed), vec![row("fk_a_fkey", "pk", "4"), row("fk_a_fkey_1", "pk1", "2"), row("fk_a_fkey_4", "pk3", "2")]);
}
