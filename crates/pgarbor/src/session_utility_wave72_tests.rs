//! End-to-end tests for Wave 72 closures (`SQL-01` `ON CONFLICT` opclass parameters,
//! `SQL-14` mixed `ALTER [FOREIGN] TABLE` with `OPTIONS` and other actions).

#[path = "session_utility_wave73_tests.rs"]
mod wave73_tests;

use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave72_on_conflict_opclass_params() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE TABLE w72_oc (a int PRIMARY KEY, b text);")?;

    // Valid opclass params parsed and ignored during arbiter matching (PG 18.7 gram.y / plancat.c).
    s.simple_query("INSERT INTO w72_oc VALUES (1, 'first') ON CONFLICT (a int4_ops (foo=1)) DO NOTHING;")?;
    s.simple_query("INSERT INTO w72_oc VALUES (1, 'ignored') ON CONFLICT (a int4_ops (foo=1)) DO NOTHING;")?;
    assert_eq!(scalar_text(&mut s, "SELECT b FROM w72_oc WHERE a = 1")?, "first");

    s.simple_query(
        "INSERT INTO w72_oc VALUES (1, 'updated') \
         ON CONFLICT (a pg_catalog.int4_ops (foo = 1, bar = 'x', baz = true, ns.k = -2, bare, esc = E'z', dq = $$y$$)) \
         DO UPDATE SET b = EXCLUDED.b;",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT b FROM w72_oc WHERE a = 1")?, "updated");

    // PG 18.7 rejects ASC/DESC in ON CONFLICT arbiter elements (42P10).
    let err = s
        .simple_query("INSERT INTO w72_oc VALUES (2, 'x') ON CONFLICT (a int4_ops (foo = 1) ASC NULLS LAST) DO NOTHING;")
        .expect_err("ASC/DESC in ON CONFLICT");
    assert_eq!(err.sqlstate.code(), "42P10");
    assert!(err.message.contains("ASC/DESC is not allowed in ON CONFLICT clause"), "err={err}");

    // Wrong access method opclass still fails during binding with 42704.
    s.simple_query("CREATE EXTENSION pg_trgm;")?;
    let err = s
        .simple_query("INSERT INTO w72_oc VALUES (2, 'x') ON CONFLICT (b gist_trgm_ops (siglen=64)) DO NOTHING;")
        .expect_err("wrong opclass for btree");
    assert_eq!(err.sqlstate.code(), "42704");

    // Malformed/empty opclass params fail with 42601.
    for bad in [
        "INSERT INTO w72_oc VALUES (2, 'x') ON CONFLICT (a int4_ops ()) DO NOTHING;",
        "INSERT INTO w72_oc VALUES (2, 'x') ON CONFLICT (a int4_ops (foo=1,)) DO NOTHING;",
        "INSERT INTO w72_oc VALUES (2, 'x') ON CONFLICT ((a) (foo=1)) DO NOTHING;",
    ] {
        let err = s.simple_query(bad).expect_err(bad);
        assert_eq!(err.sqlstate.code(), "42601", "sql={bad} err={err}");
    }
    Ok(())
}

#[test]
fn wave72_mixed_alter_foreign_table_options() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // file_fdw built-in validator: mix ADD COLUMN, ALTER COLUMN OPTIONS, table OPTIONS, SET NOT NULL, DROP COLUMN.
    let dir = std::env::temp_dir().join(format!("pgarbor_w72_fdw_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir temp dir");
    let csv = dir.join("data.csv");
    std::fs::write(&csv, "1,alpha\n2,beta\n").expect("write csv");
    let setup = format!(
        "CREATE EXTENSION file_fdw; \
         CREATE SERVER w72_fs FOREIGN DATA WRAPPER file_fdw; \
         CREATE FOREIGN TABLE w72_ft (a int, drop_me text) SERVER w72_fs OPTIONS (filename '{}', format 'text');",
        csv.display()
    );
    let setup_res = s.simple_query(&setup);
    let _ = std::fs::remove_dir_all(&dir);
    setup_res?;

    s.simple_query(
        "ALTER FOREIGN TABLE w72_ft \
           ADD COLUMN b text, \
           ALTER COLUMN b OPTIONS (ADD force_not_null 'true'), \
           OPTIONS (SET format 'csv', ADD header 'false'), \
           ALTER COLUMN a SET NOT NULL, \
           DROP COLUMN drop_me;",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(o, ',' ORDER BY o) FROM pg_foreign_table ft, unnest(ft.ftoptions) o \
             WHERE ft.ftrelid = 'w72_ft'::regclass AND o NOT LIKE 'filename=%'"
        )?,
        "format=csv,header=false"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT array_to_string(attfdwoptions, ',') FROM pg_attribute \
             WHERE attrelid = 'w72_ft'::regclass AND attname = 'b'"
        )?,
        "force_not_null=true"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT attnotnull::text FROM pg_attribute \
             WHERE attrelid = 'w72_ft'::regclass AND attname = 'a'"
        )?,
        "true"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_attribute \
             WHERE attrelid = 'w72_ft'::regclass AND attname = 'drop_me' AND NOT attisdropped"
        )?,
        "0"
    );

    // Custom PL/pgSQL FDW validator: success commits, failure rolls back ENTIRE mixed ALTER statement
    // (including DROP COLUMN and ADD COLUMN), and ADD COLUMN ... OPTIONS runs in exact written order.
    s.simple_query(
        "CREATE TABLE w72_val_log (seq int GENERATED ALWAYS AS IDENTITY, cat oid, opts text); \
         CREATE FUNCTION w72_fdw_val(text[], oid) RETURNS void LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO w72_val_log (cat, opts) VALUES ($2, array_to_string($1, ',')); \
           IF 'bad=1' = ANY($1) THEN \
             RAISE EXCEPTION 'rejected by w72_fdw_val'; \
           END IF; \
         END; $$; \
         CREATE FOREIGN DATA WRAPPER w72_fdw VALIDATOR w72_fdw_val; \
         CREATE SERVER w72_srv FOREIGN DATA WRAPPER w72_fdw; \
         CREATE FOREIGN TABLE w72_vft (a int, keep_me text) SERVER w72_srv OPTIONS (ok '1');",
    )?;
    s.simple_query("TRUNCATE w72_val_log;")?;
    s.simple_query(
        "ALTER FOREIGN TABLE w72_vft \
           ADD COLUMN b text OPTIONS (copt '3'), \
           OPTIONS (ADD good '2');",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(cat::regclass::text || ':' || opts, '|' ORDER BY seq) FROM w72_val_log"
        )?,
        "pg_attribute:copt=3|pg_foreign_table:ok=1,good=2"
    );

    let err = s
        .simple_query("ALTER FOREIGN TABLE w72_vft DROP COLUMN keep_me, ADD COLUMN c int, OPTIONS (ADD bad '1');")
        .expect_err("validator must reject");
    assert!(err.message.contains("rejected by w72_fdw_val"), "err={err}");
    // Verify DROP COLUMN keep_me, ADD COLUMN c, and option bad=1 were ALL rolled back.
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_attribute \
             WHERE attrelid = 'w72_vft'::regclass AND attname = 'keep_me' AND NOT attisdropped"
        )?,
        "1"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_attribute \
             WHERE attrelid = 'w72_vft'::regclass AND attname = 'c'"
        )?,
        "0"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT array_to_string(ftoptions, ',') FROM pg_foreign_table WHERE ftrelid = 'w72_vft'::regclass"
        )?,
        "ok=1,good=2"
    );

    // DROP COLUMN b, ALTER COLUMN b OPTIONS (...) fails with 42703.
    let err = s
        .simple_query("ALTER FOREIGN TABLE w72_vft DROP COLUMN b, ALTER COLUMN b OPTIONS (ADD x '1');")
        .expect_err("dropped col options");
    assert_eq!(err.sqlstate.code(), "42703");

    // ALTER COLUMN ctid OPTIONS (...) fails as system column (0A000).
    let err = s
        .simple_query("ALTER FOREIGN TABLE w72_vft ALTER COLUMN ctid OPTIONS (ADD x '1');")
        .expect_err("system col options");
    assert_eq!(err.sqlstate.code(), "0A000");

    // Pure OPTIONS with ONLY ... * fails with 42601.
    let err = s
        .simple_query("ALTER FOREIGN TABLE ONLY w72_vft * OPTIONS (ADD z '1');")
        .expect_err("ONLY ... *");
    assert_eq!(err.sqlstate.code(), "42601");

    // Non-foreign regular table mixing ADD COLUMN and OPTIONS fails with 42809.
    s.simple_query("CREATE TABLE w72_reg (a int);")?;
    let err = s
        .simple_query("ALTER TABLE w72_reg ADD COLUMN b int, OPTIONS (ADD x '1');")
        .expect_err("regular table OPTIONS");
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_attribute \
             WHERE attrelid = 'w72_reg'::regclass AND attname = 'b'"
        )?,
        "0"
    );
    Ok(())
}
