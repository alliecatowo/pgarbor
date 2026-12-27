//! Foreign keys on nested partitions and publication ownership through role membership. Values from
//! PostgreSQL 18.6.
use crate::support;

use pgarbor::{Database, OpenOptions};
use support::{execute, seen, session};

#[test]
fn a_foreign_key_is_validated_in_nested_partitions() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("fk.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE r(id int PRIMARY KEY); INSERT INTO r VALUES (1);
        CREATE TABLE p(a int, ref int) PARTITION BY RANGE(a);
        CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100) PARTITION BY RANGE(a);
        CREATE TABLE p11 PARTITION OF p1 FOR VALUES FROM (0) TO (10);
        INSERT INTO p VALUES (1, 1)");
    execute(&mut s, "ALTER TABLE p ADD CONSTRAINT p_fk FOREIGN KEY (ref) REFERENCES r");
    execute(&mut s, "ALTER TABLE p DROP CONSTRAINT p_fk; INSERT INTO p VALUES (2, 2)");
    assert_eq!(
        seen(&mut s, "ALTER TABLE p ADD CONSTRAINT p_fk FOREIGN KEY (ref) REFERENCES r"),
        "23503 insert or update on table \"p11\" violates foreign key constraint \"p_fk\""
    );
}

#[test]
fn a_member_of_the_owning_role_alters_and_drops_a_publication() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("pub.pga"), OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE owners; CREATE ROLE member IN ROLE owners; CREATE ROLE other;
        CREATE PUBLICATION pub; ALTER PUBLICATION pub OWNER TO postgres");
    execute(&mut s, "CREATE PUBLICATION theirs; ALTER ROLE owners SUPERUSER; ALTER PUBLICATION theirs OWNER TO owners;
        ALTER ROLE owners NOSUPERUSER");
    execute(&mut s, "SET ROLE other");
    assert_eq!(seen(&mut s, "DROP PUBLICATION theirs"), "42501 must be owner of publication theirs");
    execute(&mut s, "SET ROLE member");
    execute(&mut s, "ALTER PUBLICATION theirs SET (publish = 'insert'); DROP PUBLICATION theirs");
}
