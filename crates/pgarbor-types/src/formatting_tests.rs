use super::dch_to::{interval_to_char, timestamp_to_char, timestamptz_to_char};
use super::dch_ts::{to_date, to_timestamp};
use super::lookup;
use super::num_desc::int_to_roman;
use super::num_funcs::{
    c_exp_format, float4_to_char, float8_to_char, int4_to_char, int8_to_char, numeric_to_char,
    numeric_to_number,
};
use crate::context::FuncCtx;
use crate::datetime::{POSTGRES_EPOCH_JDATE, Tm, calendar};
use crate::datum::Datum;
use crate::func::ScalarFn;
use crate::numeric::io as nio;
use pgarbor_common::{Result, SqlState};
use crate::context::{IoConfig, TestSession};
use crate::datum::{Interval, TypeId};
use crate::registry;

fn call(f: ScalarFn, args: &[Datum]) -> Result<Datum> {
    let io = IoConfig::default();
    let sess = TestSession::default();
    let ctx = FuncCtx {
        env: registry::builtin_env(),
        io: &io,
        session: &sess,
        arg_types: &[],
        result_type: TypeId::TEXT,
        collation: 0,
    };
    f(args, &ctx)
}

fn txt(d: Result<Datum>) -> String {
    match d {
        Ok(Datum::Text(s)) => s,
        other => panic!("expected text, got {other:?}"),
    }
}

fn ts(y: i32, mo: i32, d: i32, h: i32, mi: i32, s: i32, fsec: i32) -> i64 {
    let tm = Tm {
        year: y,
        mon: mo,
        mday: d,
        hour: h,
        min: mi,
        sec: s,
        fsec,
        ..Tm::default()
    };
    calendar::tm2timestamp(&tm, None).expect("timestamp")
}

fn tsc(t: i64, fmt: &str) -> String {
    txt(call(
        timestamp_to_char,
        &[Datum::Timestamp(t), Datum::text(fmt)],
    ))
}

fn num(s: &str) -> Datum {
    Datum::Numeric(nio::parse_numeric(s).expect("numeric"))
}

fn nc(v: &str, fmt: &str) -> String {
    txt(call(numeric_to_char, &[num(v), Datum::text(fmt)]))
}

fn ic(v: i32, fmt: &str) -> String {
    txt(call(int4_to_char, &[Datum::Int4(v), Datum::text(fmt)]))
}

#[test]
fn lookup_covers_all_owned_procs() {
    for p in crate::catalog_data::PROCS
        .iter()
        .filter(|p| p.module == crate::catalog_data::ImplModule::Formatting)
    {
        assert!(
            lookup(p).is_some(),
            "missing implementation for {}",
            p.prosrc
        );
    }
}

#[test]
fn timestamp_acceptance() {
    let t = ts(2002, 4, 20, 17, 31, 12, 660_000);
    assert_eq!(tsc(t, "HH12:MI:SS"), "05:31:12");
    assert_eq!(tsc(t, "HH24:MI:SS.MS"), "17:31:12.660");
    assert_eq!(tsc(t, "HH:MI PM"), "05:31 PM");
    assert_eq!(tsc(t, "US"), "660000");
    assert_eq!(tsc(t, "FF2"), "66");
    assert_eq!(tsc(t, "SSSS"), "63072");
}

#[test]
fn timestamp_names_and_padding() {
    let t = ts(2021, 3, 5, 4, 5, 6, 0);
    assert_eq!(tsc(t, "YYYY-MM-DD HH24:MI:SS"), "2021-03-05 04:05:06");
    assert_eq!(tsc(t, "Day, DD Month YYYY"), "Friday   , 05 March     2021");
    assert_eq!(tsc(t, "FMDay, FMDD FMMonth YYYY"), "Friday, 5 March 2021");
    assert_eq!(tsc(t, "Dy Mon DY MON dy mon"), "Fri Mar FRI MAR fri mar");
    assert_eq!(tsc(t, "DDD IW Q J"), "064 09 1 2459279");
    assert_eq!(tsc(t, "RM"), "III ");
    assert_eq!(tsc(t, "FMrm"), "iii");
    assert_eq!(tsc(t, "DDth"), "05th");
    assert_eq!(tsc(t, "FMDDth"), "5th");
    assert_eq!(tsc(t, "\"Year:\" YYYY"), "Year: 2021");
    assert_eq!(tsc(t, "AD BC a.d. B.C."), "AD AD a.d. A.D.");
    assert_eq!(tsc(t, "D ID CC Y,YYY"), "6 5 21 2,021");
}

#[test]
fn timestamp_null_cases() {
    assert_eq!(
        call(timestamp_to_char, &[Datum::Timestamp(0), Datum::text("")]).unwrap(),
        Datum::Null
    );
    assert_eq!(
        call(
            timestamp_to_char,
            &[Datum::Timestamp(i64::MAX), Datum::text("YYYY")]
        )
        .unwrap(),
        Datum::Null
    );
}

#[test]
fn timestamptz_utc() {
    let t = ts(2021, 3, 5, 4, 5, 6, 0);
    let r = txt(call(
        timestamptz_to_char,
        &[
            Datum::TimestampTz(t),
            Datum::text("HH24:MI TZ TZH:TZM OF tz"),
        ],
    ));
    assert_eq!(r, "04:05 UTC +00:00 +00 utc");
}

#[test]
fn interval_to_char_basic() {
    let iv = Interval::new(0, 0, (15 * 3600 + 2 * 60 + 12) * 1_000_000);
    assert_eq!(
        txt(call(
            interval_to_char,
            &[Datum::Interval(iv), Datum::text("HH24:MI:SS")]
        )),
        "15:02:12"
    );
    let err = call(interval_to_char, &[Datum::Interval(iv), Datum::text("Day")]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_DATETIME_FORMAT);
}

#[test]
fn number_acceptance() {
    assert_eq!(
        txt(call(
            float4_to_char,
            &[Datum::Float4(125.8), Datum::text("999D99")]
        )),
        " 125.80"
    );
    assert_eq!(nc("-0.1", "FM9.99"), "-.1");
    assert_eq!(ic(485, "RN"), "        CDLXXXV");
}

#[test]
fn number_to_char_misc() {
    assert_eq!(ic(485, "999"), " 485");
    assert_eq!(ic(-485, "999"), "-485");
    assert_eq!(ic(12, "99"), " 12");
    assert_eq!(ic(1234, "FM9,999"), "1,234");
    assert_eq!(ic(-5, "999PR"), "  <5>");
    assert_eq!(ic(5, "S999"), "  +5");
    assert_eq!(ic(12345, "99"), " ##");
    assert_eq!(ic(485, "FMRN"), "CDLXXXV");
    assert_eq!(ic(0, "9"), " 0");
    assert_eq!(nc("1234.5", "9,999.99"), " 1,234.50");
    assert_eq!(nc("-12.345", "99.99"), "-12.35");
    assert_eq!(nc("0.5", "0.9"), " 0.5");
    assert_eq!(nc("1234.5", "9.99EEEE"), " 1.23e+03");
    assert_eq!(
        txt(call(int8_to_char, &[Datum::Int8(42), Datum::text("0000")])),
        " 0042"
    );
    assert_eq!(
        txt(call(
            float8_to_char,
            &[Datum::Float8(1.5), Datum::text("9.99")]
        )),
        " 1.50"
    );
}

#[test]
fn number_format_errors() {
    let e = call(int4_to_char, &[Datum::Int4(1), Datum::text("9.9.9")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    let e = call(int4_to_char, &[Datum::Int4(1), Datum::text("RN9PR")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
}

#[test]
fn multiplying_by_a_power_of_ten_detects_overflow() {
    // Values from PostgreSQL 18.7: the V scaling raises "integer out of range" instead of wrapping.
    let e = call(int4_to_char, &[Datum::Int4(i32::MAX), Datum::text("V9")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::NUMERIC_VALUE_OUT_OF_RANGE);
    assert_eq!(e.message, "integer out of range");
    assert_eq!(ic(12, "V99"), " ##");
}

#[test]
fn to_number_cases() {
    let r = call(
        numeric_to_number,
        &[Datum::text("12,454.8-"), Datum::text("99G999D9S")],
    )
    .unwrap();
    assert_eq!(r, num("-12454.8"));
    let r = call(
        numeric_to_number,
        &[Datum::text("1,234.5"), Datum::text("9,999.9")],
    )
    .unwrap();
    assert_eq!(r, num("1234.5"));
    let r = call(
        numeric_to_number,
        &[Datum::text("CDLXXXV"), Datum::text("RN")],
    )
    .unwrap();
    assert_eq!(r, num("485"));
    let r = call(
        numeric_to_number,
        &[Datum::text("<12.5>"), Datum::text("999.9PR")],
    )
    .unwrap();
    assert_eq!(r, num("-12.5"));
    assert_eq!(
        call(numeric_to_number, &[Datum::text("1"), Datum::text("")]).unwrap(),
        Datum::Null
    );
}

#[test]
fn to_date_cases() {
    let r = call(
        to_date,
        &[Datum::text("05 Dec 2000"), Datum::text("DD Mon YYYY")],
    )
    .unwrap();
    assert_eq!(
        r,
        Datum::Date(calendar::date2j(2000, 12, 5) - POSTGRES_EPOCH_JDATE)
    );
    let r = call(
        to_date,
        &[Datum::text("2021-03-05"), Datum::text("YYYY-MM-DD")],
    )
    .unwrap();
    assert_eq!(
        r,
        Datum::Date(calendar::date2j(2021, 3, 5) - POSTGRES_EPOCH_JDATE)
    );
    let e = call(
        to_date,
        &[Datum::text("2021-02-30"), Datum::text("YYYY-MM-DD")],
    )
    .unwrap_err();
    assert_eq!(e.sqlstate, SqlState::DATETIME_FIELD_OVERFLOW);
    assert_eq!(
        e.message,
        "date/time field value out of range: \"2021-02-30\""
    );
    let e = call(to_date, &[Datum::text("xx"), Datum::text("MON")]).unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_DATETIME_FORMAT);
    assert_eq!(e.message, "invalid value \"xx\" for \"MON\"");
}

#[test]
fn to_timestamp_cases() {
    let r = call(
        to_timestamp,
        &[
            Datum::text("2021-03-05 14:30:15"),
            Datum::text("YYYY-MM-DD HH24:MI:SS"),
        ],
    )
    .unwrap();
    assert_eq!(r, Datum::TimestampTz(ts(2021, 3, 5, 14, 30, 15, 0)));
    let r = call(
        to_timestamp,
        &[
            Datum::text("2021-03-05 03:04 PM"),
            Datum::text("YYYY-MM-DD HH:MI PM"),
        ],
    )
    .unwrap();
    assert_eq!(r, Datum::TimestampTz(ts(2021, 3, 5, 15, 4, 0, 0)));
    let r = call(
        to_timestamp,
        &[
            Datum::text("2021-03-05 10:00 +05:30"),
            Datum::text("YYYY-MM-DD HH24:MI TZH:TZM"),
        ],
    )
    .unwrap();
    assert_eq!(r, Datum::TimestampTz(ts(2021, 3, 5, 4, 30, 0, 0)));
    let e = call(
        to_timestamp,
        &[
            Datum::text("2021-03-05 13:00 PM"),
            Datum::text("YYYY-MM-DD HH:MI PM"),
        ],
    )
    .unwrap_err();
    assert_eq!(e.sqlstate, SqlState::INVALID_DATETIME_FORMAT);
}

#[test]
fn roman_numerals() {
    assert_eq!(int_to_roman(1994), "MCMXCIV");
    assert_eq!(int_to_roman(0), "###############");
    assert_eq!(int_to_roman(4000), "###############");
}

#[test]
fn c_exp_format_exponents() {
    assert_eq!(c_exp_format(0.0, 2), "+0.00e+00");
    assert_eq!(c_exp_format(-0.0, 2), "-0.00e+00");
    assert_eq!(c_exp_format(1234.5, 2), "+1.23e+03");
    assert_eq!(c_exp_format(-1234.5, 2), "-1.23e+03");
    assert_eq!(c_exp_format(0.00123, 2), "+1.23e-03");
    assert_eq!(c_exp_format(-0.00123, 2), "-1.23e-03");
    assert_eq!(c_exp_format(1.5e100, 1), "+1.5e+100");
    assert_eq!(c_exp_format(1.5e-100, 1), "+1.5e-100");
}
