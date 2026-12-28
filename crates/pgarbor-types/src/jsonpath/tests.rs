use super::datetime::Zone;
use super::exec::{execute, Item, Vars};
use super::*;
use crate::context::IoConfig;
use crate::json::io::format_jsonb;
use crate::json::parse::parse_jsonb;
use std::borrow::Cow;

fn run(doc: &str, path: &str) -> std::result::Result<Vec<String>, String> {
    let doc = parse_jsonb(doc).unwrap();
    let io = IoConfig::default();
    let found = execute(
        &parse(path).unwrap(),
        Item::Json(Cow::Borrowed(&doc)),
        &Vars::default(),
        Zone { io: &io, use_tz: false, ctype: Default::default() },
        crate::text::encoding::UTF8,
        false,
    )
    .map_err(|e| e.into_inner().message)?;
    Ok(found.items.iter().map(|i| format_jsonb(&i.to_jsonb().unwrap()).unwrap()).collect())
}

fn ok(doc: &str, path: &str) -> Vec<String> {
    run(doc, path).unwrap()
}

#[test]
fn canonical_text() {
    for (input, output) in [
        ("$.a.b[1 to last, 3] ?(@ > 1 && @ < 2 || !(@ == 3)).type()", "$.\"a\".\"b\"[1 to last,3]?(@ > 1 && @ < 2 || !(@ == 3)).type()"),
        (
            "strict $.** ?(exists(@.a) || (@ starts with $\"x y\") || @ like_regex \"^a\" flag \"qi\")",
            "strict $.**?((exists (@.\"a\") || @ starts with $\"x y\") || @ like_regex \"^a\" flag \"iq\")",
        ),
        ("$.**{2}.a.**{1 to last}.**{last}.*[*]", "$.**{2}.\"a\".**{1 to last}.**{last}.*[*]"),
        ("1 + 2 * -$.a % (3 - 1)", "(1 + (2 * -$.\"a\") % (3 - 1))"),
        ("(1).type()", "(1).type()"),
        ("- $.a", "(-$.\"a\")"),
        ("+(1+2)", "(+(1 + 2))"),
        ("(($.a == 1) is unknown)", "($.\"a\" == 1) is unknown"),
        ("0x1F", "31"),
        ("1_000", "1000"),
        (".5", "0.5"),
        ("$.a.decimal(5,2).datetime(\"YYYY\").time_tz(3)", "$.\"a\".decimal(5,2).datetime(\"YYYY\").time_tz(3)"),
    ] {
        assert_eq!(canonicalize(input).unwrap(), output, "{input}");
    }
}

#[test]
fn syntax_errors() {
    for (input, message) in [
        ("@", "@ is not allowed in root expressions"),
        ("last", "LAST is allowed only in array subscripts"),
        ("$.", "syntax error at end of jsonpath input"),
        ("$[;]", "syntax error at end of jsonpath input"),
        ("$ abc ", "syntax error at or near \" \" of jsonpath input"),
        ("$[abc/*c*/]", "syntax error at or near \"]\" of jsonpath input"),
        ("$ $", "syntax error at or near \"$\" of jsonpath input"),
        ("1a", "trailing junk after numeric literal at or near \"1a\" of jsonpath input"),
        ("1e", "trailing junk after numeric literal at or near \"1e\" of jsonpath input"),
        ("1e+", "invalid numeric literal at or near \"1e+\" of jsonpath input"),
        ("1.type()", "trailing junk after numeric literal at or near \"1.t\" of jsonpath input"),
        ("1_000_.5", "trailing junk after numeric literal at or near \"1_000_\" of jsonpath input"),
        ("0x0y", "syntax error at end of jsonpath input"),
        (r#""\u""#, r#"invalid Unicode escape sequence at or near "\u" of jsonpath input"#),
        (r#""\u0041\u00""#, r#"invalid Unicode escape sequence at or near "\u0041\u00" of jsonpath input"#),
        (r#""\x1""#, r#"invalid hexadecimal character sequence at or near "\x1" of jsonpath input"#),
        ("$.boo()", "syntax error at or near \"(\" of jsonpath input"),
        ("\"abc", "unterminated quoted string at end of jsonpath input"),
    ] {
        assert_eq!(canonicalize(input).unwrap_err().message, message, "{input}");
    }
    assert!(canonicalize("1__0").is_err());
    assert!(canonicalize("0x_1").is_err());
}

#[test]
fn keyvalue_ids_follow_the_binary_layout() {
    let doc = r#"{"x":[{"a":1,"b":"x"}],"y":{"c":1.5,"d":[{"e":1}]}}"#;
    assert_eq!(
        ok(doc, "$.x.keyvalue()"),
        [r#"{"id": 32, "key": "a", "value": 1}"#, r#"{"id": 32, "key": "b", "value": "x"}"#]
    );
    assert_eq!(ok(doc, "$.y.d[*].keyvalue()"), [r#"{"id": 112, "key": "e", "value": 1}"#]);
}

#[test]
fn methods_and_predicates() {
    assert_eq!(ok("12.5", "$.bigint()"), ["13"]);
    assert_eq!(ok("1.50", "$.string()"), ["\"1.50\""]);
    assert_eq!(ok("[1,2,3]", "$[1.7]"), ["2"]);
    assert_eq!(ok("[1,0,3]", "$[*] ? (1 / @ > 0)"), ["1", "3"]);
    assert_eq!(ok("{\"a\":null}", "$.a != null"), ["false"]);
    assert_eq!(ok("[1,\"a\"]", "strict $[*] == 1"), ["null"]);
    assert_eq!(ok("\"2023-08-15 1:02:03+01\"", "$.datetime()"), ["\"2023-08-15T01:02:03+01:00\""]);
    assert_eq!(
        run("\"2023-08-15\"", "$.timestamp_tz()").unwrap_err(),
        "cannot convert value from date to timestamptz without time zone usage"
    );
    assert_eq!(run("[1,2,3]", "strict $[2 to 1]").unwrap_err(), "jsonpath array subscript is out of bounds");
}

#[test]
fn long_operator_chains_do_not_overflow_the_stack() {
    let sum = format!("${}", " + 1".repeat(10_000));
    let printed = parse(&sum).unwrap().to_text().unwrap();
    assert!(printed.ends_with(" + 1)"));
    assert_eq!(run("1", &sum).unwrap(), ["10001"]);
    let any = format!("$ ? (@ == 0{})", " || @ == 1".repeat(5_000));
    assert_eq!(run("1", &any).unwrap(), ["1"]);
    let long = format!("${}", " + 1".repeat(200_000));
    assert_eq!(parse(&long).unwrap_err().message, "stack depth limit exceeded");
}

#[test]
fn wide_independent_index_expressions_are_not_a_deep_operator_chain() {
    let path = format!("$[{}]", vec!["0+0"; 16_001].join(","));
    assert!(parse(&path).is_ok());
}

#[test]
fn radix_literals_are_arbitrary_precision() {
    assert_eq!(run("1", "0x100000000000000000000000000000000").unwrap(), ["340282366920938463463374607431768211456"]);
}


#[test]
fn lax_existence_checks_stop_at_the_first_item() {
    let exists = |doc: &str, path: &str| {
        let doc = parse_jsonb(doc).ok()?;
        let path = parse(path).ok()?;
        let vars = Vars::default();
        let io = IoConfig::default();
        let zone = Zone { io: &io, use_tz: false, ctype: Default::default() };
        super::exec::execute_exists(&path, Item::owned(doc), &vars, zone, crate::text::encoding::UTF8, false).ok().map(|f| !f.items.is_empty())
    };
    assert_eq!(exists(r#"[1, "x"]"#, "$[*].abs()"), Some(true));
    assert_eq!(exists(r#"[1, "x"]"#, "-$[*]"), Some(true));
    assert_eq!(exists(r#"["x", 1]"#, "$[*].abs()"), None);
    assert_eq!(exists(r#"[1, "x"]"#, "strict $[*].abs()"), None);
}

#[test]
fn like_regex_classes_are_those_of_the_database_locale() {
    // PostgreSQL 18.6, database with lc_ctype C: jsonb_path_exists('"é"', '$ ? (@ like_regex "^\\w$")') is false.
    use crate::text::locale::Ctype;
    let pattern = r"^\w$";
    let ascii = crate::jsonpath::exec::compile_regex(pattern, "", Ctype::Ascii).expect("compiles");
    let unicode = crate::jsonpath::exec::compile_regex(pattern, "", Ctype::Unicode).expect("compiles");
    assert!(!crate::text::regex::is_match(&ascii, "\u{e9}").expect("runs"));
    assert!(crate::text::regex::is_match(&unicode, "\u{e9}").expect("runs"));
}

#[test]
fn method_precision_is_range_checked_when_the_path_runs() {
    let io = IoConfig::default();
    let path = super::parse("$.time(12345678901)").expect("the scanner takes any unsigned integer");
    let zone = Zone { io: &io, use_tz: false, ctype: Default::default() };
    let doc = Item::owned(crate::json::Jsonb::String("12:34:56".into()));
    let error = super::exec::execute(&path, doc, &Default::default(), zone, crate::text::encoding::UTF8, false).map(|_| ()).unwrap_err();
    assert_eq!(error.message, "time precision of jsonpath item method .time() is out of range for type integer");
}

#[test]
fn datetime_takes_zone_abbreviations_and_compares_dates_past_the_timestamp_range() {
    let io = IoConfig::default();
    let zone = || Zone { io: &io, use_tz: false, ctype: Default::default() };
    let parsed = super::datetime::Dt::parse("2017-03-10T12:34:56.789EST").expect("an abbreviation is a zone");
    assert_eq!(parsed.format().unwrap(), "2017-03-10T12:34:56.789-05:00");
    let late = super::datetime::Dt::parse("1000000-01-01").expect("date");
    let early = super::datetime::Dt::parse("2020-01-01 12:00:00").expect("timestamp");
    assert_eq!(late.compare(early, &zone()).unwrap(), Some(std::cmp::Ordering::Greater));
}
