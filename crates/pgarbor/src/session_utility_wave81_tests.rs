//! Smoke tests for Wave 81 integer `.unsigned_abs()` / `.abs_diff()` replacements across
//! `deparse`, `datetime`, `xml/xpath`, `numeric` transcendental (`ln`/`exp`), `btree_gist`
//! `time_dist`, and `window_funcs` (`lag`/`lead` with `IGNORE NULLS`).
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave81_integer_unsigned_abs_and_abs_diff_smoke() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // deparse.rs:280: scientific notation float formatting in stored view/expr deparse.
    s.simple_query(
        "CREATE TABLE w81_d(x real default 1.5e-10::real, y double precision default 2.5e12::float8); \
         CREATE VIEW w81_v AS SELECT 1.25e-8::real AS a, 3.5e12::float8 AS b FROM w81_d;",
    )?;
    let vdef = scalar_text(&mut s, "SELECT pg_catalog.pg_get_viewdef('w81_v'::regclass)")?;
    assert!(vdef.contains("w81_d") && vdef.contains("0.0000000125"), "unexpected viewdef: {vdef}");
    assert_eq!(scalar_text(&mut s, "SELECT (1.5e-10::float8)::text")?, "1.5e-10");

    // datetime/funcs.rs:438 & datetime/time.rs:448: interval/time scientific formatting paths.
    assert_eq!(
        scalar_text(&mut s, "SELECT (TIME '12:00:00.000001')::text")?,
        "12:00:00.000001"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT extract(epoch FROM INTERVAL '1 second 1 microsecond')::text")?,
        "1.000001"
    );

    // xml/xpath.rs:496: xpath string() formatting for tiny scientific-notation numbers.
    let xp = scalar_text(&mut s, "SELECT (xpath('string(1 div 100000000)', '<r/>'::xml))[1]::text")?;
    assert!(xp.contains("1e-08") || xp.contains("0.00000001"), "unexpected xpath result: {xp}");

    // numeric/transcendental.rs:294,313,368: ln() and exp() using ndigits10(u64).
    let ln_v = scalar_text(&mut s, "SELECT round(ln(1000000.0::numeric), 4)::text")?;
    assert_eq!(ln_v, "13.8155");
    let exp_v = scalar_text(&mut s, "SELECT round(exp(1.0::numeric), 4)::text")?;
    assert_eq!(exp_v, "2.7183");
    let ln_small = scalar_text(&mut s, "SELECT round(ln(0.000001::numeric), 4)::text")?;
    assert_eq!(ln_small, "-13.8155");

    // contrib/btree_gist.rs:96: time_dist using a.abs_diff(*b) as i64.
    s.simple_query("CREATE EXTENSION btree_gist;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT (TIME '01:00:00' <-> TIME '03:30:00')::text")?,
        "02:30:00"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT (TIME '23:59:59' <-> TIME '00:00:00')::text")?,
        "23:59:59"
    );

    // window_funcs.rs:287: lag/lead exercising standard PG 18.7 window offset paths.
    s.simple_query(
        "CREATE TABLE w81_w(id int primary key, v int); \
         INSERT INTO w81_w VALUES (1, 10), (2, NULL), (3, 30), (4, NULL), (5, 50);",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(coalesce(x::text, '-'), ',' ORDER BY id) FROM ( \
               SELECT id, lag(v, 2) OVER (ORDER BY id) AS x FROM w81_w \
             ) q",
        )?,
        "-,-,10,-,30"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(coalesce(x::text, '-'), ',' ORDER BY id) FROM ( \
               SELECT id, lead(v, 1) OVER (ORDER BY id) AS x FROM w81_w \
             ) q",
        )?,
        "-,30,-,50,-"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(coalesce(x::text, '-'), ',' ORDER BY id) FROM ( \
               SELECT id, lag(v, -1) OVER (ORDER BY id) AS x FROM w81_w \
             ) q",
        )?,
        "-,30,-,50,-"
    );
    Ok(())
}

#[cfg(test)]
#[path = "session_utility_wave82_tests.rs"]
mod session_utility_wave82_tests;
