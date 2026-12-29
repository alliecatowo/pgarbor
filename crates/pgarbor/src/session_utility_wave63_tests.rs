//! End-to-end tests for Wave 63 closures (`CAT-09`, `SQL-26`, `D-P2-2`).

use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave63_cat09_sql26_and_nested_cursor_dml() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // CAT-09: metadata mutations on built-in template0 succeed, CREATE DATABASE still works,
    // and DROP DATABASE template0 stays honestly refused with 0A000.
    s.simple_query("ALTER DATABASE template0 SET search_path = public;")?;
    s.simple_query("ALTER DATABASE template0 CONNECTION LIMIT 5;")?;
    s.simple_query("CREATE DATABASE w63_db TEMPLATE template0;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT datconnlimit::text || '|' || array_to_string(coalesce((SELECT setconfig FROM pg_db_role_setting WHERE setdatabase = pg_database.oid AND setrole = 0), ARRAY[]::text[]), ',') FROM pg_database WHERE datname = 'template0'",
        )?,
        "5|search_path=public"
    );
    s.simple_query("ALTER DATABASE template0 IS_TEMPLATE false;")?;
    let err = s
        .simple_query("DROP DATABASE template0;")
        .expect_err("DROP DATABASE template0 must fail 0A000");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.message.contains("template database"), "unexpected: {}", err.message);

    // SQL-26: INSERT INTO auto-updatable view VALUES (DEFAULT, generate_series(1, 2)) inherits
    // the base table default; INSTEAD OF INSERT trigger view passes NULL for DEFAULT.
    s.simple_query(
        "CREATE TABLE w63_t(a int DEFAULT 7, b int); \
         CREATE VIEW w63_v_auto AS SELECT a, b FROM w63_t; \
         INSERT INTO w63_v_auto VALUES (DEFAULT, generate_series(1, 2));",
    )?;
    assert_eq!(
        scalar_text(&mut s, "SELECT string_agg(a::text || ':' || b::text, ',' ORDER BY b) FROM w63_t")?,
        "7:1,7:2"
    );
    s.simple_query(
        "CREATE TABLE w63_ti(a int DEFAULT 7, b int); \
         CREATE VIEW w63_v_io AS SELECT a, b FROM w63_ti; \
         CREATE FUNCTION w63_f_io() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN INSERT INTO w63_ti VALUES (coalesce(NEW.a, 99), NEW.b); RETURN NEW; END $$; \
         CREATE TRIGGER w63_tr_io INSTEAD OF INSERT ON w63_v_io FOR EACH ROW EXECUTE FUNCTION w63_f_io(); \
         INSERT INTO w63_v_io VALUES (DEFAULT, generate_series(1, 2));",
    )?;
    assert_eq!(
        scalar_text(&mut s, "SELECT string_agg(a::text || ':' || b::text, ',' ORDER BY b) FROM w63_ti")?,
        "99:1,99:2"
    );

    // D-P2-2: nested subquery modifying CTE in DECLARE CURSOR emits exact PG 18.7 0A000 message.
    let err = s
        .simple_query(
            "BEGIN; DECLARE c_w63 CURSOR FOR SELECT * FROM (WITH d AS (DELETE FROM w63_t RETURNING *) SELECT * FROM d) sub;",
        )
        .expect_err("nested modifying CTE cursor must fail 0A000");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert_eq!(err.message, "WITH clause containing a data-modifying statement must be at the top level");
    s.simple_query("ROLLBACK;")?;
    Ok(())
}
