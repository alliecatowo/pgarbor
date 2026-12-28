//! `pg_timezone_names` and `pg_timezone_abbrevs`. Expected rows are PostgreSQL 18.6's.

use crate::support;

use pgarbor_types::Datum;
use support::{execute, rows};

use crate::support::text_datum as text;

#[test]
fn zone_names_carry_the_current_offset() {
    let (_db, mut s) = crate::support::open_main();
    assert_eq!(
        rows(
            &mut s,
            "SELECT name, abbrev, utc_offset::text, is_dst FROM pg_timezone_names \
             WHERE name IN ('UTC', 'Asia/Kolkata', 'Etc/GMT+3') ORDER BY name COLLATE \"C\""
        ),
        [
            [text("Asia/Kolkata"), text("IST"), text("05:30:00"), Datum::Bool(false)],
            [text("Etc/GMT+3"), text("-03"), text("-03:00:00"), Datum::Bool(false)],
            [text("UTC"), text("UTC"), text("00:00:00"), Datum::Bool(false)],
        ]
    );
}

#[test]
fn abbreviations_follow_the_session_zone() {
    let (_db, mut s) = crate::support::open_main();
    let query = "SELECT abbrev, utc_offset::text, is_dst FROM pg_timezone_abbrevs WHERE abbrev IN ('EST', 'LMT') ORDER BY 1";
    assert_eq!(rows(&mut s, query), [[text("EST"), text("-05:00:00"), Datum::Bool(false)]]);
    execute(&mut s, "SET timezone = 'America/New_York'");
    assert_eq!(
        rows(&mut s, query),
        [
            [text("EST"), text("-05:00:00"), Datum::Bool(false)],
            [text("LMT"), text("-04:56:02"), Datum::Bool(false)],
        ]
    );
}
