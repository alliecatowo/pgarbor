//! Where the referencing and the referenced column have no operator across their types, PG casts the
//! referencing column, never the key (`ri_GenerateQual`). Values from PostgreSQL 18.7.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn actions_cast_the_referencing_column_to_the_key_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE e AS ENUM ('1', '2')");
    execute(&mut s, "CREATE FUNCTION e_int(e) RETURNS int LANGUAGE sql IMMUTABLE AS $$SELECT $1::text::int$$");
    execute(&mut s, "CREATE CAST (e AS int) WITH FUNCTION e_int(e) AS IMPLICIT");
    execute(&mut s, "CREATE TABLE pk (id int PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE fk (v e REFERENCES pk ON DELETE CASCADE ON UPDATE CASCADE)");
    execute(&mut s, "INSERT INTO pk VALUES (1), (2)");
    execute(&mut s, "INSERT INTO fk VALUES ('1'), ('2')");
    execute(&mut s, "DELETE FROM pk WHERE id = 1");
    assert_eq!(rows(&mut s, "SELECT v::text FROM fk"), [vec![Datum::Text("2".into())]]);
    let err = s.simple_query("UPDATE pk SET id = 3 WHERE id = 2").unwrap_err();
    assert!(err.to_string().contains("column \"v\" is of type e but expression is of type integer"), "{err}");

    // Several numeric values are one float8 key.
    execute(&mut s, "CREATE TABLE pf (id float8 PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE ff (n numeric REFERENCES pf ON DELETE CASCADE)");
    execute(&mut s, "INSERT INTO pf VALUES (0.1)");
    execute(&mut s, "INSERT INTO ff VALUES (0.1000000000000000000001)");
    execute(&mut s, "DELETE FROM pf");
    assert!(rows(&mut s, "SELECT n FROM ff").is_empty());

    execute(&mut s, "CREATE TABLE p4 (id int PRIMARY KEY)");
    execute(&mut s, "CREATE TABLE f8 (n bigint REFERENCES p4)");
    let err = s.simple_query("INSERT INTO f8 VALUES (10000000000)").unwrap_err();
    assert!(err.to_string().contains("violates foreign key constraint \"f8_n_fkey\""), "{err}");
}
