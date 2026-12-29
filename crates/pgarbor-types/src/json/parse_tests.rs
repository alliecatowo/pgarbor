use super::*;
use crate::numeric::io::parse_numeric;

fn detail_of<T: std::fmt::Debug>(r: Result<T>) -> (String, String) {
    let e = r.expect_err("expected an error");
    assert_eq!(e.sqlstate.code(), "22P02");
    assert_eq!(e.message, "invalid input syntax for type json");
    (e.message.clone(), e.detail.clone().unwrap_or_default())
}

#[test]
fn bad_token_details() {
    assert_eq!(detail_of(validate_json("{a")).1, "Token \"a\" is invalid.");
    assert_eq!(detail_of(validate_json("01")).1, "Token \"01\" is invalid.");
    assert_eq!(detail_of(validate_json("1.")).1, "Token \"1.\" is invalid.");
    assert_eq!(detail_of(validate_json("tru")).1, "Token \"tru\" is invalid.");
    assert_eq!(detail_of(validate_json("\"abc")).1, "Token \"\"abc\" is invalid.");
    assert_eq!(detail_of(validate_json("[1,2] x")).1, "Token \"x\" is invalid.");
}

#[test]
fn structure_details() {
    assert_eq!(detail_of(validate_json("{\"a\":}")).1, "Expected JSON value, but found \"}\".");
    assert_eq!(detail_of(validate_json("[1,2")).1, "The input string ended unexpectedly.");
    assert_eq!(detail_of(validate_json("")).1, "The input string ended unexpectedly.");
    assert_eq!(detail_of(validate_json("1 2")).1, "Expected end of input, but found \"2\".");
    assert_eq!(detail_of(validate_json("[1 2]")).1, "Expected \",\" or \"]\", but found \"2\".");
    assert_eq!(detail_of(validate_json("{\"a\" 1}")).1, "Expected \":\", but found \"1\".");
    assert_eq!(detail_of(validate_json("{\"a\":1 \"b\":2}")).1, "Expected \",\" or \"}\", but found \"\"b\"\".");
    assert_eq!(detail_of(validate_json("{1:2}")).1, "Expected string or \"}\", but found \"1\".");
    assert_eq!(detail_of(validate_json("{\"a\":1,1:2}")).1, "Expected string, but found \"1\".");
    assert_eq!(detail_of(validate_json("[1,]")).1, "Expected JSON value, but found \"]\".");
}

#[test]
fn string_details() {
    assert_eq!(detail_of(validate_json("\"\\x\"")).1, "Escape sequence \"\\x\" is invalid.");
    assert_eq!(detail_of(validate_json("\"\\u12x4\"")).1, "\"\\u\" must be followed by four hexadecimal digits.");
    assert_eq!(detail_of(validate_json("\"a\nb\"")).1, "Character with value 0x0a must be escaped.");
    assert_eq!(
        detail_of(parse_jsonb("\"\\ud83d\"")).1,
        "Unicode low surrogate must follow a high surrogate."
    );
    assert_eq!(
        detail_of(parse_jsonb("\"\\ud83d\\ud83d\"")).1,
        "Unicode high surrogate must not follow a high surrogate."
    );
    assert_eq!(detail_of(parse_jsonb("\"\\ude00\"")).1, "Unicode low surrogate must follow a high surrogate.");
}

#[test]
fn json_accepts_lone_surrogates_and_nul_escape() {
    assert!(validate_json("\"\\ud83d\"").is_ok());
    assert!(validate_json("\"\\u0000\"").is_ok());
    assert!(validate_json("{\"a\" : [1, -0.5e+10, true, false, null, \"\\/\\b\\f\\n\\r\\t\"]}\n").is_ok());
}

#[test]
fn jsonb_nul_escape_is_22p05() {
    let e = parse_jsonb("\"\\u0000\"").expect_err("nul escape");
    assert_eq!(e.sqlstate.code(), "22P05");
    assert_eq!(e.message, "unsupported Unicode escape sequence");
    assert_eq!(e.detail.as_deref(), Some("\\u0000 cannot be converted to text."));
}

#[test]
fn jsonb_duplicate_keys_last_wins_and_sorted() {
    let j = parse_jsonb("{\"a\":1,\"a\":2}").expect("valid");
    assert_eq!(
        j,
        Jsonb::Object(vec![("a".to_string(), Jsonb::Number(parse_numeric("2").expect("n")))])
    );
    let j = parse_jsonb("{\"b\":1,\"aa\":2,\"a\":3}").expect("valid");
    let keys: Vec<&str> = match &j {
        Jsonb::Object(p) => p.iter().map(|(k, _)| k.as_str()).collect(),
        _ => panic!("object expected"),
    };
    assert_eq!(keys, vec!["a", "b", "aa"]);
}

#[test]
fn json_value_preserves_order_and_spelling() {
    let v = parse_json_value("{\"a\":1.0e2,\"a\":3}").expect("valid");
    assert_eq!(
        v,
        JsonValue::Object(vec![
            ("a".to_string(), JsonValue::Number("1.0e2".to_string())),
            ("a".to_string(), JsonValue::Number("3".to_string())),
        ])
    );
}

#[test]
fn nesting_limit() {
    let ok = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
    assert!(validate_json(&ok).is_ok());
    let too_deep = "[".repeat(MAX_DEPTH + 1);
    let e = validate_json(&too_deep).expect_err("too deep");
    assert_eq!(e.sqlstate.code(), "54001");
    assert_eq!(e.message, "stack depth limit exceeded");
}

// Run the complete lifecycle in a child process: stack overflow aborts rather than unwinds.
#[test]
fn nested_json_lifecycle_subprocess() {
    const CHILD: &str = "PGARBOR_JSON_DEPTH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "json::parse::tests::nested_json_lifecycle_subprocess", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .expect("start depth regression subprocess");
        assert!(status.success(), "JSON lifecycle subprocess failed: {status}");
        return;
    }
    std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(|| {
        for (open, close) in [("[", "]"), ("{\"a\":", "}")] {
            let text = format!("{}0{}", open.repeat(MAX_DEPTH), close.repeat(MAX_DEPTH));
            let value = parse_jsonb(&text).expect("supported depth");
            let clone = value.clone();
            assert_eq!(crate::json::ops::compare_jsonb(&value, &clone).expect("compare"), std::cmp::Ordering::Equal);
            let formatted = crate::json::io::format_jsonb(&value).expect("format");
            assert_eq!(parse_jsonb(&formatted).expect("round trip"), value);
            crate::json::io::format_jsonb_pretty(&value).expect("pretty format");
            let column = crate::keycodec::KeyColumn::asc(crate::TypeId::new(crate::oids::JSONB, -1));
            crate::keycodec::encode_key_vec(crate::registry::builtin_env(), &[column],
                &[crate::Datum::Jsonb(value.clone())]).expect("index key encoding");
            let plain = parse_json_value(&text).expect("plain JSON tree");
            drop(plain.clone());
            drop(plain);
            drop(clone);
            drop(value);
            for depth in [MAX_DEPTH + 1, 6000] {
                let too_deep = format!("{}0{}", open.repeat(depth), close.repeat(depth));
                assert_eq!(parse_jsonb(&too_deep).expect_err("depth rejected").sqlstate.code(), "54001");
                assert_eq!(parse_json_value(&too_deep).expect_err("depth rejected").sqlstate.code(), "54001");
                assert_eq!(validate_json(&too_deep).expect_err("depth rejected").sqlstate.code(), "54001");
            }
        }
    }).expect("start 2 MiB thread").join().expect("lifecycle thread");
}
