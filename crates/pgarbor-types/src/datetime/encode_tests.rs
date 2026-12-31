use super::*;

fn ymd(year: i32, mon: i32, mday: i32) -> Tm {
    Tm { year, mon, mday, ..Default::default() }
}

fn hms(hour: i32, min: i32, sec: i32, fsec: i32) -> Tm {
    Tm { year: 2024, mon: 2, mday: 29, hour, min, sec, fsec, ..Default::default() }
}

fn iv(year: i32, mon: i32, mday: i32, hour: i64, min: i32, sec: i32, usec: i32) -> Itm {
    Itm { year, mon, mday, hour, min, sec, usec }
}

#[test]
fn iso_dates() {
    assert_eq!(encode_date_only(&ymd(2024, 2, 29), DateStyle::Iso, DateOrder::Mdy).unwrap(), "2024-02-29");
    assert_eq!(encode_date_only(&ymd(10000, 1, 1), DateStyle::Iso, DateOrder::Mdy).unwrap(), "10000-01-01");
    // 44 BC is astronomical year -43.
    assert_eq!(encode_date_only(&ymd(-43, 3, 15), DateStyle::Iso, DateOrder::Mdy).unwrap(), "0044-03-15 BC");
    // Year 0 is 1 BC.
    assert_eq!(encode_date_only(&ymd(0, 1, 1), DateStyle::Iso, DateOrder::Mdy).unwrap(), "0001-01-01 BC");
}

#[test]
fn other_date_styles() {
    let d = ymd(2024, 2, 29);
    assert_eq!(encode_date_only(&d, DateStyle::Postgres, DateOrder::Mdy).unwrap(), "02-29-2024");
    assert_eq!(encode_date_only(&d, DateStyle::Postgres, DateOrder::Dmy).unwrap(), "29-02-2024");
    assert_eq!(encode_date_only(&d, DateStyle::Sql, DateOrder::Mdy).unwrap(), "02/29/2024");
    assert_eq!(encode_date_only(&d, DateStyle::Sql, DateOrder::Dmy).unwrap(), "29/02/2024");
    assert_eq!(encode_date_only(&d, DateStyle::German, DateOrder::Mdy).unwrap(), "29.02.2024");
}

#[test]
fn invalid_month_is_error_not_panic() {
    assert!(encode_date_only(&ymd(2024, 13, 1), DateStyle::Iso, DateOrder::Mdy).is_err());
}

#[test]
fn timestamps_iso() {
    let t = Tm { year: 2024, mon: 2, mday: 29, hour: 7, min: 31, sec: 2, fsec: 500_000, ..Default::default() };
    assert_eq!(
        encode_date_time(&t, Some(0), Some("UTC"), DateStyle::Iso, DateOrder::Mdy).unwrap(),
        "2024-02-29 07:31:02.5+00"
    );
    let t2 = hms(13, 1, 2, 0);
    assert_eq!(
        encode_date_time(&t2, Some(19800), None, DateStyle::Iso, DateOrder::Mdy).unwrap(),
        "2024-02-29 13:01:02-05:30"
    );
    // Without a zone, no suffix.
    assert_eq!(encode_date_time(&t2, None, None, DateStyle::Iso, DateOrder::Mdy).unwrap(), "2024-02-29 13:01:02");
}

#[test]
fn timestamp_postgres_and_sql_styles() {
    let t = hms(13, 1, 2, 500_000);
    assert_eq!(
        encode_date_time(&t, Some(0), Some("UTC"), DateStyle::Postgres, DateOrder::Mdy).unwrap(),
        "Thu Feb 29 13:01:02.5 2024 UTC"
    );
    assert_eq!(
        encode_date_time(&t, Some(0), None, DateStyle::Postgres, DateOrder::Mdy).unwrap(),
        "Thu Feb 29 13:01:02.5 2024 +00"
    );
    assert_eq!(
        encode_date_time(&t, None, None, DateStyle::Sql, DateOrder::Dmy).unwrap(),
        "29/02/2024 13:01:02.5"
    );
    assert_eq!(
        encode_date_time(&t, None, None, DateStyle::German, DateOrder::Mdy).unwrap(),
        "29.02.2024 13:01:02.5"
    );
}

#[test]
fn bc_timestamp_postgres_style_suffix() {
    let t = Tm { year: -43, mon: 3, mday: 15, hour: 0, min: 0, sec: 0, fsec: 0, ..Default::default() };
    let s = encode_date_time(&t, None, None, DateStyle::Postgres, DateOrder::Mdy).unwrap();
    assert!(s.ends_with(" 0044 BC"), "{s}");
}

#[test]
fn time_and_timetz() {
    assert_eq!(encode_time_only(&hms(13, 1, 2, 500_000), None, DateStyle::Iso).unwrap(), "13:01:02.5");
    assert_eq!(encode_time_only(&hms(0, 0, 0, 0), Some(-19815), DateStyle::Iso).unwrap(), "00:00:00+05:30:15");
    assert_eq!(encode_time_only(&hms(4, 5, 6, 0), Some(28800), DateStyle::Iso).unwrap(), "04:05:06-08");
    assert_eq!(encode_time_only(&hms(12, 34, 56, 789_000), Some(-19800), DateStyle::Iso).unwrap(), "12:34:56.789+05:30");
}

#[test]
fn timezone_offsets() {
    assert_eq!(encode_timezone(0).unwrap(), "+00");
    assert_eq!(encode_timezone(-19800).unwrap(), "+05:30");
    assert_eq!(encode_timezone(28800).unwrap(), "-08");
    assert_eq!(encode_timezone(-19815).unwrap(), "+05:30:15");
}

#[test]
fn append_seconds_fraction() {
    let mut s = String::new();
    append_seconds(&mut s, 6, 700_000, 6, false);
    assert_eq!(s, "6.7");
    s.clear();
    append_seconds(&mut s, 6, 0, 6, true);
    assert_eq!(s, "06");
    s.clear();
    append_seconds(&mut s, 6, 534_400, 6, true);
    assert_eq!(s, "06.5344");
}

#[test]
fn interval_postgres_style() {
    let style = IntervalStyle::Postgres;
    assert_eq!(encode_interval(&iv(1, 2, 3, 4, 5, 6, 700_000), style).unwrap(), "1 year 2 mons 3 days 04:05:06.7");
    assert_eq!(encode_interval(&iv(0, 0, -1, -2, 0, 0, 0), style).unwrap(), "-1 days -02:00:00");
    assert_eq!(encode_interval(&iv(0, -1, 2, 0, 0, 0, 0), style).unwrap(), "-1 mons +2 days");
    assert_eq!(encode_interval(&iv(0, 0, 0, 0, 0, 0, 0), style).unwrap(), "00:00:00");
    assert_eq!(encode_interval(&iv(0, 0, 0, 36, 0, 0, 0), style).unwrap(), "36:00:00");
    assert_eq!(encode_interval(&iv(0, 1, 21, 10, 17, 8, 534_400), style).unwrap(), "1 mon 21 days 10:17:08.5344");
}

#[test]
fn interval_sql_standard_style() {
    let style = IntervalStyle::SqlStandard;
    assert_eq!(encode_interval(&iv(1, 2, 3, 4, 5, 6, 700_000), style).unwrap(), "+1-2 +3 +4:05:06.7");
    assert_eq!(encode_interval(&iv(0, 0, 0, 0, 0, 0, 0), style).unwrap(), "0");
    assert_eq!(encode_interval(&iv(0, 0, -1, -2, 0, 0, 0), style).unwrap(), "-1 2:00:00");
    assert_eq!(encode_interval(&iv(1, 2, 0, 0, 0, 0, 0), style).unwrap(), "1-2");
}

#[test]
fn interval_iso8601_style() {
    let style = IntervalStyle::Iso8601;
    assert_eq!(encode_interval(&iv(1, 2, 3, 4, 5, 6, 700_000), style).unwrap(), "P1Y2M3DT4H5M6.7S");
    assert_eq!(encode_interval(&iv(0, 0, 0, 0, 0, 0, 0), style).unwrap(), "PT0S");
}

#[test]
fn interval_verbose_style() {
    let style = IntervalStyle::PostgresVerbose;
    assert_eq!(
        encode_interval(&iv(1, 2, 3, 4, 5, 6, 700_000), style).unwrap(),
        "@ 1 year 2 mons 3 days 4 hours 5 mins 6.7 secs"
    );
    assert_eq!(encode_interval(&iv(0, 0, -1, -2, 0, 0, 0), style).unwrap(), "@ 1 day 2 hours ago");
    assert_eq!(encode_interval(&iv(0, 0, 0, 0, 0, 0, 0), style).unwrap(), "@ 0");
}
