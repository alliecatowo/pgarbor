//! End-to-end tests for Wave 74 closures: `TYP-42` (`domain_in`), `CAT-EXT-01` (built-in
//! operator commutator/negator linking), and `CAT-EXT-TS` (nested thesaurus `XX000`).
use super::{scalar_text, Database, Result, SessionOptions};
use crate::OpenOptions;

#[path = "session_utility_wave75_tests.rs"]
mod wave75_tests;

#[test]
fn wave74_domain_in_end_to_end() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    for sql in [
        "CREATE DOMAIN pos_int AS int CHECK (VALUE > 0)",
        "CREATE DOMAIN nn_int AS int NOT NULL",
        "CREATE DOMAIN chk_nn_int AS int CHECK (VALUE IS NOT NULL)",
        "CREATE DOMAIN only_null_int AS int CHECK (VALUE IS NULL)",
        "CREATE DOMAIN short_txt AS varchar(5)",
        "CREATE DOMAIN nested_short AS short_txt CHECK (VALUE <> 'bad')",
    ] {
        s.simple_query(sql)?;
    }

    // Valid input returns non-null; displaying `any` directly is 0A000.
    assert_eq!(scalar_text(&mut s, "SELECT (pg_catalog.domain_in('42', 'pos_int'::regtype, -1) IS NOT NULL)::text")?, "true");
    // Non-(-1) typmod argument is ignored (PG reads typtypmod from domain chain).
    assert_eq!(scalar_text(&mut s, "SELECT (pg_catalog.domain_in('hello', 'nested_short'::regtype, 999) IS NOT NULL)::text")?, "true");
    let disp = s.simple_query("SELECT pg_catalog.domain_in('42', 'pos_int'::regtype, -1)")?;
    let crate::types::StatementResult::Rows { columns, rows, .. } = &disp[0].result else {
        panic!("expected rows from domain_in");
    };
    assert_eq!(columns[0].type_oid, pgarbor_types::oids::ANY);
    let io_cfg = pgarbor_types::context::IoConfig::default();
    let io_ctx = pgarbor_types::IoCtx::new(pgarbor_types::registry::builtin_env(), &io_cfg);
    let err = pgarbor_types::io::output(
        &io_ctx,
        pgarbor_types::TypeId::new(columns[0].type_oid, columns[0].type_mod),
        &rows[0][0],
    )
    .expect_err("display any");
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.message.contains("cannot display a value of type any"), "err={err}");

    // CHECK violations (23514), NOT NULL on NULL input (23502), NULL allowed on nullable CHECK domains, empty int4 (22P02).
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in('-1', 'pos_int'::regtype, -1) IS NULL").expect_err("chk").sqlstate.code(), "23514");
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in(NULL, 'nn_int'::regtype, -1) IS NULL").expect_err("not null").sqlstate.code(), "23502");
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in(NULL, 'chk_nn_int'::regtype, -1) IS NULL").expect_err("chk is not null").sqlstate.code(), "23514");
    assert_eq!(scalar_text(&mut s, "SELECT (pg_catalog.domain_in(NULL, 'only_null_int'::regtype, -1) IS NULL)::text")?, "true");
    assert_eq!(scalar_text(&mut s, "SELECT (pg_catalog.domain_in(NULL, 'pos_int'::regtype, -1) IS NULL)::text")?, "true");
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in('', 'pos_int'::regtype, -1) IS NULL").expect_err("empty int4").sqlstate.code(), "22P02");

    // Nested domain with varchar(5) typmod (valid + 22001 + CHECK 23514).
    assert_eq!(scalar_text(&mut s, "SELECT (pg_catalog.domain_in('hello', 'nested_short'::regtype, -1) IS NOT NULL)::text")?, "true");
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in('toolong', 'nested_short'::regtype, -1) IS NULL").expect_err("len").sqlstate.code(), "22001");
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in('bad', 'nested_short'::regtype, -1) IS NULL").expect_err("nested chk").sqlstate.code(), "23514");

    // Non-domain (42804), missing OID 0 (42704), NULL domain OID -> NULL.
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in('42', 'int4'::regtype, -1) IS NULL").expect_err("non-domain").sqlstate.code(), "42804");
    assert_eq!(s.simple_query("SELECT pg_catalog.domain_in('42', 0::oid, -1) IS NULL").expect_err("missing oid").sqlstate.code(), "42704");
    assert_eq!(scalar_text(&mut s, "SELECT (pg_catalog.domain_in('42', NULL, -1) IS NULL)::text")?, "true");
    Ok(())
}

#[test]
fn wave74_builtin_operator_links_end_to_end() -> Result<()> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("w74_op.pga");
    let db = Database::create(&path, OpenOptions::default())?;
    let mut s = db.session("main", SessionOptions::default())?;
    for sql in [
        "CREATE ROLE w74_user LOGIN",
        "GRANT CREATE ON SCHEMA public TO w74_user",
        "CREATE FUNCTION poly_true(polygon, polygon) RETURNS bool LANGUAGE sql AS $$ SELECT true $$",
        "CREATE FUNCTION poly_i4(polygon, polygon) RETURNS int4 LANGUAGE sql AS $$ SELECT 1 $$",
        "CREATE OPERATOR public.<~> (LEFTARG = polygon, RIGHTARG = polygon, FUNCTION = poly_true, COMMUTATOR = OPERATOR(pg_catalog.<<))",
        "CREATE OPERATOR public.<!> (LEFTARG = polygon, RIGHTARG = polygon, FUNCTION = poly_true)",
        "ALTER OPERATOR public.<!>(polygon, polygon) SET (NEGATOR = OPERATOR(pg_catalog.<<))",
    ] {
        s.simple_query(sql)?;
    }

    // Both commutator and negator links visible via name-filtered pg_operator scan.
    let link_sql =
        "SELECT (c.oprname, n.oprname)::text \
         FROM pg_catalog.pg_operator o \
         JOIN pg_catalog.pg_operator c ON c.oid = o.oprcom \
         JOIN pg_catalog.pg_operator n ON n.oid = o.oprnegate \
         WHERE o.oprname = '<<' AND o.oprleft = 'polygon'::regtype AND o.oprright = 'polygon'::regtype";
    assert_eq!(scalar_text(&mut s, link_sql)?, "(<~>,<!>)");

    // Return-type mismatch (42P13), commutator conflict (42P13), negator conflict (42P13),
    // compiled-in commutator conflict (42P13), and no orphan operators left behind.
    for (label, sql) in [
        ("ret mismatch", "CREATE OPERATOR public.<+!> (LEFTARG = polygon, RIGHTARG = polygon, FUNCTION = poly_i4, COMMUTATOR = OPERATOR(pg_catalog.<<))"),
        ("comm conflict", "CREATE OPERATOR public.<~~> (LEFTARG = polygon, RIGHTARG = polygon, FUNCTION = poly_true, COMMUTATOR = OPERATOR(pg_catalog.<<))"),
        ("neg conflict", "CREATE OPERATOR public.<!!> (LEFTARG = polygon, RIGHTARG = polygon, FUNCTION = poly_true, NEGATOR = OPERATOR(pg_catalog.<<))"),
        ("builtin conflict", "CREATE OPERATOR public.<=!> (LEFTARG = int4, RIGHTARG = int4, FUNCTION = pg_catalog.int4eq, COMMUTATOR = OPERATOR(pg_catalog.=))"),
    ] {
        let err = s.simple_query(sql).expect_err(label);
        assert_eq!(err.sqlstate.code(), "42P13", "{label}: {err}");
    }
    assert_eq!(
        scalar_text(&mut s, "SELECT count(*)::text FROM pg_catalog.pg_operator WHERE oprname IN ('<+!>','<~~>','<!!>','<=!>')")?,
        "0"
    );

    // Non-superuser rejected with 42501 for both COMMUTATOR and NEGATOR into built-in operators.
    s.simple_query("SET ROLE w74_user")?;
    for (label, clause) in [("comm", "COMMUTATOR"), ("neg", "NEGATOR")] {
        let err = s
            .simple_query(&format!("CREATE OPERATOR public.<#> (LEFTARG = polygon, RIGHTARG = polygon, FUNCTION = poly_true, {clause} = OPERATOR(pg_catalog.&<))"))
            .expect_err(label);
        assert_eq!(err.sqlstate.code(), "42501", "{label}: {err}");
    }
    s.simple_query("RESET ROLE")?;

    // Reopen from disk to prove BuiltinOperatorLink serde round-trip persistence.
    s.close();
    db.close()?;
    drop(db);
    let db = Database::open(&path, OpenOptions::default())?;
    let mut s = db.session("main", SessionOptions::default())?;
    assert_eq!(scalar_text(&mut s, link_sql)?, "(<~>,<!>)");

    // Partial DROP clears only oprcom while preserving oprnegate; dropping second clears to (0,0).
    s.simple_query("DROP OPERATOR public.<~>(polygon, polygon)")?;
    let partial = scalar_text(
        &mut s,
        "SELECT (o.oprcom = 0, n.oprname)::text \
         FROM pg_catalog.pg_operator o \
         JOIN pg_catalog.pg_operator n ON n.oid = o.oprnegate \
         WHERE o.oprname = '<<' AND o.oprleft = 'polygon'::regtype AND o.oprright = 'polygon'::regtype",
    )?;
    assert_eq!(partial, "(t,<!>)");
    s.simple_query("DROP OPERATOR public.<!>(polygon, polygon)")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT (oprcom, oprnegate)::text FROM pg_catalog.pg_operator \
             WHERE oprname = '<<' AND oprleft = 'polygon'::regtype AND oprright = 'polygon'::regtype",
        )?,
        "(0,0)"
    );
    s.close();
    db.close()?;
    Ok(())
}

#[test]
fn wave74_nested_thesaurus_returns_pg18_xx000() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "CREATE TEXT SEARCH DICTIONARY public.th_a (TEMPLATE = thesaurus, DictFile = thesaurus_sample, Dictionary = english_stem)",
    )?;

    // PG 18.7 dict_thesaurus.c:798-799 raises XX000 when a thesaurus invokes a nested thesaurus.
    let nested = s
        .simple_query(
            "CREATE TEXT SEARCH DICTIONARY public.th_b (TEMPLATE = thesaurus, DictFile = thesaurus_sample, Dictionary = public.th_a)",
        )
        .expect_err("nested thesaurus");
    assert_eq!(nested.sqlstate.code(), "XX000");
    assert_eq!(nested.message, "forbidden call of thesaurus or nested call");

    // Self-ALTER also sees th_a's thesaurus template and rejects with XX000 (never commits a cycle).
    let cyc = s
        .simple_query("ALTER TEXT SEARCH DICTIONARY public.th_a (Dictionary = public.th_a)")
        .expect_err("self alter");
    assert_eq!(cyc.sqlstate.code(), "XX000");
    assert_eq!(cyc.message, "forbidden call of thesaurus or nested call");
    Ok(())
}
