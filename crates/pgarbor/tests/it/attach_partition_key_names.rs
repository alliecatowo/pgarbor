//! The name of a foreign key that ATTACH PARTITION gives a partition which already uses the parent key's name.

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn attached_partition_takes_the_first_free_name() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE p (id bigint NOT NULL, abc bigint, CONSTRAINT dummy_constr FOREIGN KEY (abc) REFERENCES p (id), PRIMARY KEY (id)) PARTITION BY LIST (id)");
    execute(&mut s, "CREATE TABLE p1 (id bigint NOT NULL, abc bigint, PRIMARY KEY (id), CONSTRAINT dummy_constr CHECK (true))");
    execute(&mut s, "ALTER TABLE p ATTACH PARTITION p1 FOR VALUES IN ('1')");
    let names = rows(&mut s, "SELECT conname::text FROM pg_constraint WHERE conrelid = 'p1'::regclass AND contype = 'f'");
    assert_eq!(names, [[Datum::text("dummy_constr_1".to_string())]]);
}
