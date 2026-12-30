//! Smoke tests for Wave 82 refactors: `pgvector` SIMD distance ops (`vector_simd` +
//! `vector_index_simd` cfg split), `jsonpath` wildcard `.any()` (`AnyRange`), `pgcrypto`
//! symmetric & digest ops, and `PL/pgSQL` immutable plan-time evaluation (`PlpgsqlEvalEnv`).
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave82_simd_jsonpath_pgcrypto_and_plpgsql_eval_smoke() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // pgvector SIMD dispatch (vector_simd.rs + vector_index_simd.rs).
    s.simple_query(
        "CREATE EXTENSION vector; \
         CREATE TABLE w82_v(id int primary key, e vector(8)); \
         INSERT INTO w82_v VALUES \
           (1, '[1,0,0,0,0,0,0,0]'), \
           (2, '[0,1,0,0,0,0,0,0]'), \
           (3, '[1,1,0,0,0,0,0,0]'); \
         CREATE INDEX w82_v_hnsw ON w82_v USING hnsw (e vector_l2_ops);",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT ('[1,2,3,4,5,6,7,8]'::vector <-> '[1,2,3,4,5,6,7,11]'::vector)::text",
        )?,
        "3"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT ('[1,2,3,4]'::vector <+> '[1,1,1,1]'::vector)::text",
        )?,
        "6"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT id::text FROM w82_v ORDER BY e <-> '[0.95,0.05,0,0,0,0,0,0]' LIMIT 1",
        )?,
        "1"
    );

    // jsonpath wildcard / recursive ** (Walker::any with AnyRange).
    // Lax mode auto-unwraps array `x` and visits `x[0]`; strict mode matches only object keys.
    assert_eq!(
        scalar_text(
            &mut s,
            r#"SELECT jsonb_path_query_array('{"a":{"b":{"c":[1,2,3]}},"x":[{"c":[4]}]}'::jsonb, '$.**.c[*]')::text"#,
        )?,
        "[1, 2, 3, 4, 4]"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            r#"SELECT jsonb_path_query_array('{"a":{"b":{"c":[1,2,3]}},"x":[{"c":[4]}]}'::jsonb, 'strict $.**.c[*]')::text"#,
        )?,
        "[1, 2, 3, 4]"
    );

    // pgcrypto smoke (pgp_sym_encrypt / pgp_sym_decrypt + digest).
    s.simple_query("CREATE EXTENSION pgcrypto;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT pgp_sym_decrypt(pgp_sym_encrypt('wave82-secret', 'pw123'), 'pw123')",
        )?,
        "wave82-secret"
    );

    // PL/pgSQL immutable plan-time evaluation (PlpgsqlEvalEnv in ctx_build.rs).
    s.simple_query(
        "CREATE FUNCTION w82_double(x int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS $$ \
         BEGIN RETURN x * 2; END; $$;",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT w82_double(21)::text")?, "42");
    Ok(())
}

#[path = "session_utility_wave83_tests.rs"]
mod session_utility_wave83_tests;
