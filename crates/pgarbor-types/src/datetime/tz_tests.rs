use super::{
    abbrev_at_utc, fixed_offset_setting, lookup_zone, offset_at_utc, parse_numeric_offset, parse_timezone_setting,
    DtErr, TimeZoneSetting, ZoneSpec, DEFAULT_ABBREVS, fold_cmp,
};
use pgarbor_common::SqlState;
use std::cmp::Ordering;

fn fixed(name: &str, secs: i32) -> TimeZoneSetting {
    TimeZoneSetting::Fixed { name: name.to_string(), secs_east: secs }
}

#[test]
fn utc_family_settings() {
    for w in ["UTC", "utc", "GMT", "Etc/UTC", "Z", "zulu"] {
        assert_eq!(parse_timezone_setting(w).expect("utc"), TimeZoneSetting::Utc);
    }
}

#[test]
fn posix_rule_strings_resolve() {
    // Accepted and refused like PostgreSQL 18.6 `AT TIME ZONE`.
    for name in ["<+02>-2", "utc+3", "123", "pst8pdt", "ab+3", "<a>1", "x/y+3", "utc+3 junk"] {
        assert!(lookup_zone(name).unwrap().is_ok(), "{name}");
    }
    for name in ["168", "abc", "<+02>", "foo/bar", "3,x", "gmt+200"] {
        assert!(lookup_zone(name).unwrap().is_err(), "{name}");
    }
}

#[test]
fn fixed_posix_settings_name_their_abbreviation() {
    // PostgreSQL 18.6 `to_char(ts, 'TZ')`.
    for (value, abbrev) in [("<+0530>-5:30", "+0530"), ("utc+3", "UTC"), ("+05:30", ""), ("-8", "-08"), ("foo-5:30", "FOO")] {
        let setting = parse_timezone_setting(value).unwrap();
        assert_eq!(super::abbrev_at_utc(&setting, 0).unwrap(), abbrev, "{value}");
    }
}

#[test]
fn posix_numeric_and_interval_settings() {
    assert_eq!(parse_timezone_setting("+05:30").expect("posix"), fixed("+05:30", -19800));
    assert_eq!(parse_timezone_setting("UTC+3").expect("posix"), fixed("UTC+3", -10800));
    // a colon-prefixed name is a zone file only: the file's own name is the canonical one
    assert_eq!(parse_timezone_setting(":UTC").expect("file"), TimeZoneSetting::Named("UTC".into()));
    assert!(parse_timezone_setting(":UTC+3").is_err());
    assert!(parse_timezone_setting("::UTC").is_err());
    assert!(parse_timezone_setting(":").is_err());
    assert_eq!(parse_timezone_setting("UTC-3").expect("posix"), fixed("UTC-3", 10800));
    assert_eq!(parse_timezone_setting("-8").expect("numeric"), fixed("<-08>+08", -28800));
    assert_eq!(parse_timezone_setting("8").expect("numeric"), fixed("<+08>-08", 28800));
    assert_eq!(parse_timezone_setting("interval '-08:00'").expect("interval"), fixed("<-08>+08", -28800));
}

#[test]
fn interval_settings_reject_trailing_text() {
    assert!(parse_timezone_setting("INTERVAL '02:00' nonsense").is_err());
    assert!(parse_timezone_setting("INTERVAL '02:00' HOUR TO MINUTE").is_err());
    assert_eq!(parse_timezone_setting("INTERVAL '1 hour'").expect("unit"), fixed("<+01>-01", 3600));
}

#[test]
fn fixed_offset_names() {
    assert_eq!(fixed_offset_setting(-28800).expect("fixed"), fixed("<-08>+08", -28800));
    assert_eq!(fixed_offset_setting(19800).expect("fixed"), fixed("<+05:30>-05:30", 19800));
    assert_eq!(offset_at_utc(&fixed("x", -28800), 0).expect("offset"), -28800);
    assert_eq!(abbrev_at_utc(&fixed("<-08>+08", -28800), 0).expect("abbrev"), "-08");
    assert_eq!(abbrev_at_utc(&fixed("UTC+4", -14400), 0).expect("abbrev"), "UTC");
    assert_eq!(abbrev_at_utc(&fixed("+05:30", -19800), 0).expect("abbrev"), "");
    assert_eq!(abbrev_at_utc(&TimeZoneSetting::Utc, 0).expect("abbrev"), "UTC");
}

#[test]
fn iana_names_and_errors() {
    assert_eq!(
        parse_timezone_setting("america/new_york").expect("iana"),
        TimeZoneSetting::Named("America/New_York".to_string())
    );
    assert_eq!(parse_timezone_setting("Etc/GMT+3").expect("iana"), fixed("Etc/GMT+3", -10800));
    let err = parse_timezone_setting("Mars/Base").expect_err("unknown zone");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(err.message, "invalid value for parameter \"TimeZone\": \"Mars/Base\"");
    let range = parse_timezone_setting("+16").expect_err("out of range");
    assert_eq!(range.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    for huge in ["-1e30", "1e30", "1e309", "-1e309", "99999999999999999999"] {
        let err = parse_timezone_setting(huge).expect_err(huge);
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "{huge}");
        assert_eq!(err.detail.as_deref(), Some("UTC timezone offset is out of range."), "{huge}");
    }
    assert!(super::fixed_setting_checked(i64::MIN, "min").is_err());
    assert!(super::fixed_setting_checked(i64::MAX, "max").is_err());
}

#[test]
fn an_abbreviation_with_history_stands_for_its_zone() {
    assert_eq!(super::region_zone_name("MSK"), "Europe/Moscow");
    assert_eq!(super::region_zone_name("Asia/Tokyo"), "Asia/Tokyo");
}

#[test]
fn abbreviations_rejected_as_session_zone() {
    // Oracle (PG 18.6): SET TIME ZONE 'PST' / 'EST' -> 22023; abbreviations stay valid in input.
    for name in ["PST", "EST", "MST", "HST"] {
        let err = parse_timezone_setting(name).expect_err("abbreviation is not a session zone");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(err.message, format!("invalid value for parameter \"TimeZone\": \"{name}\""));
    }
    assert_eq!(
        parse_timezone_setting("PST8PDT").expect("posix-style zone"),
        TimeZoneSetting::Named("PST8PDT".to_string())
    );
    assert_eq!(
        lookup_zone("est").expect("lookup"),
        Ok(ZoneSpec::Fixed { secs_east: -18000, abbrev: Some("EST".to_string()) })
    );
}

#[test]
fn zone_lookup() {
    assert_eq!(
        lookup_zone("pst").expect("lookup"),
        Ok(ZoneSpec::Fixed { secs_east: -28800, abbrev: Some("PST".to_string()) })
    );
    assert_eq!(
        lookup_zone("gmt").expect("lookup"),
        Ok(ZoneSpec::Fixed { secs_east: 0, abbrev: Some("GMT".to_string()) })
    );
    assert_eq!(
        lookup_zone("america/new_york").expect("lookup"),
        Ok(ZoneSpec::Region("America/New_York".to_string()))
    );
    assert_eq!(lookup_zone("art").expect("lookup"), Ok(ZoneSpec::Region("art".to_string())));
    assert_eq!(lookup_zone("mars/base").expect("lookup"), Err(DtErr::BadTimezone("mars/base".to_string())));
}

#[test]
fn posix_rule_strings_read_their_capitals() {
    // PostgreSQL 18.6 accepts the rule markers in either case: `timezone` and `AT TIME ZONE` give
    // 2024-07-01 12:00 UTC as 05:00 for PST8PDT, M3.2.0, M11.1.0 and for the lowercase spelling.
    let written = "PST8PDT,M3.2.0,M11.1.0";
    assert_eq!(lookup_zone(written).expect("lookup"), Ok(ZoneSpec::Region(written.to_string())));
    let lower = written.to_ascii_lowercase();
    assert_eq!(lookup_zone(&lower).expect("lookup"), Ok(ZoneSpec::Region(lower.clone())));
}

#[test]
fn numeric_offsets() {
    assert_eq!(parse_numeric_offset("+05:30").expect("offset"), Ok(19800));
    assert_eq!(parse_numeric_offset("+0530").expect("offset"), Ok(19800));
    assert_eq!(parse_numeric_offset("-8").expect("offset"), Ok(-28800));
    assert_eq!(parse_numeric_offset("+16:00").expect("offset"), Err(DtErr::TzDispOverflow));
    assert_eq!(parse_numeric_offset("+05:60").expect("offset"), Err(DtErr::TzDispOverflow));
    assert_eq!(parse_numeric_offset("05:30").expect("offset"), Err(DtErr::BadFormat));
}

#[test]
fn tables_are_sorted_and_unique() {
    assert!(DEFAULT_ABBREVS.windows(2).all(|w| fold_cmp(w[0].0, w[1].0) == Ordering::Less));
}

#[cfg(test)]
mod dyn_abbrev_tests {
    use super::super::*;

    /// 2011-12-18 00:00 as a local PostgreSQL timestamp (microseconds since 2000-01-01).
    const DEC_18_2011: i64 = (1_324_166_400 - 946_684_800) * 1_000_000;

    #[test]
    fn session_zone_knows_its_lmt_as_a_fixed_offset() {
        // America/Los_Angeles LMT is -07:52:58 and was used once, so the abbreviation is fixed (PG isfixed).
        let pacific = TimeZoneSetting::Named("America/Los_Angeles".to_string());
        assert_eq!(session_abbrev(&pacific, "lmt").unwrap(), SessionAbbrev::Fixed(-28_378));
        assert_eq!(session_abbrev(&pacific, "zzz").unwrap(), SessionAbbrev::Unknown);
        // PST8PDT is a POSIX string to PostgreSQL 18.6, which knows no LMT for it.
        let posix = TimeZoneSetting::Named("PST8PDT".to_string());
        assert_eq!(session_abbrev(&posix, "lmt").unwrap(), SessionAbbrev::Unknown);
    }

    #[test]
    fn zone_abbreviation_follows_its_zone_at_the_local_time() {
        // MSK belongs to Europe/Moscow, which was at +04 in December 2011.
        assert_eq!(dyn_abbrev_offset_at_local(&TimeZoneSetting::Utc, "msk", false, DEC_18_2011).unwrap(), 14_400);
    }
}
