//! Time zone, formatting and float output behavior. Expected values were taken from PostgreSQL 18.6.
use crate::support;
use support::execute;

use crate::support::text_cell as text;

#[test]
fn folded_age_uses_the_session_zone() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "SET timezone = 'America/New_York'");
    assert_eq!(
        text(&mut s, "SELECT age('2024-07-01 12:00'::timestamptz, '2024-01-01 12:00'::timestamptz)::text"),
        "6 mons"
    );
}

#[test]
fn int2_casts_to_oid_types() {
    let (_db, mut s) = crate::support::open_main();
    assert_eq!(
        text(&mut s, "SELECT concat_ws(' ', 1::int2::oid, 23::int2::regtype, (-1)::int2::oid)"),
        "1 integer 4294967295"
    );
}

#[test]
fn iso_week_patterns_work_on_intervals() {
    let (_db, mut s) = crate::support::open_main();
    assert_eq!(text(&mut s, "SELECT to_char('1000 hours'::interval, 'YY IW')"), "00 48");
}

#[test]
fn to_char_spells_non_finite_floats_like_postgresql() {
    let (_db, mut s) = crate::support::open_main();
    assert_eq!(
        text(&mut s, "SELECT concat_ws('|', to_char('infinity'::float8, 'S999'), to_char('infinity'::float4, 'TH999'), to_char('nan'::float8, '999'))"),
        "+###| ###| NaN"
    );
}
