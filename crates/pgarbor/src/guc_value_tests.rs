//! Unit tests for `guc_value`.
use super::*;
use crate::guc_def::{find_def, GucContext};

fn def(name: &str) -> &'static GucDef {
    find_def(name).expect("parameter exists in the generated table")
}

fn custom(
    vartype: GucType,
    unit: &'static str,
    min: &'static str,
    max: &'static str,
    enumvals: &'static [&'static str],
) -> GucDef {
    GucDef {
        name: "test_param",
        category: "",
        short_desc: "",
        extra_desc: "",
        context: GucContext::User,
        vartype,
        unit,
        min_val: min,
        max_val: max,
        enumvals,
        boot_val: "",
        report: false,
    }
}

fn expect_err(r: Result<String>) -> PgError {
    match r {
        Err(e) => e,
        Ok(v) => panic!("expected an error, got {v:?}"),
    }
}

#[test]
fn bool_prefixes() {
    assert_eq!(parse_bool("of").unwrap(), None);
    assert_eq!(parse_bool("o").unwrap(), None);
    assert_eq!(parse_bool("on").unwrap(), Some(true));
    assert_eq!(parse_bool("off").unwrap(), Some(false));
    assert_eq!(parse_bool("tr").unwrap(), Some(true));
    assert_eq!(parse_bool("t").unwrap(), Some(true));
    assert_eq!(parse_bool("f").unwrap(), Some(false));
    assert_eq!(parse_bool("y").unwrap(), Some(true));
    assert_eq!(parse_bool("n").unwrap(), Some(false));
    assert_eq!(parse_bool("1").unwrap(), Some(true));
    assert_eq!(parse_bool("0").unwrap(), Some(false));
    assert_eq!(parse_bool("  OFF ").unwrap(), Some(false));
    assert_eq!(parse_bool("").unwrap(), None);
    assert_eq!(parse_bool("x").unwrap(), None);
}

#[test]
fn bool_error_text() {
    let e = expect_err(normalize(def("standard_conforming_strings"), "x"));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "parameter \"standard_conforming_strings\" requires a Boolean value");
}

#[test]
fn memory_units_normalize() {
    assert_eq!(normalize(def("work_mem"), "4MB").unwrap(), "4MB");
    assert_eq!(normalize(def("work_mem"), "100").unwrap(), "100kB");
    assert_eq!(normalize(def("work_mem"), "0.5MB").unwrap(), "512kB");
    assert_eq!(format_int(def("work_mem"), 0).unwrap(), "0");
    assert_eq!(format_int(def("work_mem"), -1).unwrap(), "-1");
    assert_eq!(format_int(def("work_mem"), 1025).unwrap(), "1025kB");
}

#[test]
fn time_units_normalize() {
    let st = def("statement_timeout");
    assert_eq!(normalize(st, "1s").unwrap(), "1s");
    assert_eq!(normalize(st, "1500").unwrap(), "1500ms");
    assert_eq!(parse_int(st, "0.5s").unwrap(), 500);
    assert_eq!(format_int(st, 1000).unwrap(), "1s");
    assert_eq!(format_int(st, 60000).unwrap(), "1min");
    assert_eq!(format_int(st, 1500).unwrap(), "1500ms");
    assert_eq!(format_int(st, 3_600_000).unwrap(), "1h");
}

#[test]
fn range_error_text() {
    let e = expect_err(normalize(def("extra_float_digits"), "5"));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "5 is outside the valid range for parameter \"extra_float_digits\" (-15 .. 3)");
    let e = expect_err(normalize(def("work_mem"), "-1"));
    assert_eq!(
        e.message,
        "-1 kB is outside the valid range for parameter \"work_mem\" (64 kB .. 2147483647 kB)"
    );
}

#[test]
fn unit_and_syntax_errors() {
    let e = expect_err(normalize(def("work_mem"), "4XB"));
    assert_eq!(e.message, "invalid value for parameter \"work_mem\": \"4XB\"");
    assert_eq!(
        e.hint.as_deref(),
        Some("Valid units for this parameter are \"B\", \"kB\", \"MB\", \"GB\", and \"TB\".")
    );
    let e = expect_err(normalize(def("statement_timeout"), "5 xx"));
    assert_eq!(
        e.hint.as_deref(),
        Some("Valid units for this parameter are \"us\", \"ms\", \"s\", \"min\", \"h\", and \"d\".")
    );
    let e = expect_err(normalize(def("work_mem"), "abc"));
    assert_eq!(e.message, "invalid value for parameter \"work_mem\": \"abc\"");
    assert_eq!(e.hint, None);
    let e = expect_err(normalize(def("work_mem"), "99999999999"));
    assert_eq!(e.hint.as_deref(), Some("Value exceeds integer range."));
}

#[test]
fn enum_normalize_and_hint() {
    let e = expect_err(normalize(def("bytea_output"), "x"));
    assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(e.message, "invalid value for parameter \"bytea_output\": \"x\"");
    assert_eq!(e.hint.as_deref(), Some("Available values: escape, hex."));
    assert_eq!(normalize(def("bytea_output"), "HEX").unwrap(), "hex");

    static VALS: &[&str] = &["on", "off", "partial"];
    let d = custom(GucType::Enum, "", "", "", VALS);
    assert_eq!(normalize(&d, "TRUE").unwrap(), "on");
    assert_eq!(normalize(&d, "no").unwrap(), "off");
    assert_eq!(normalize(&d, "PARTIAL").unwrap(), "partial");
}

#[test]
fn real_formatting() {
    let d = custom(GucType::Real, "", "0", "1000", &[]);
    assert_eq!(format_real(&d, 0.1).unwrap(), "0.1");
    assert_eq!(format_real(&d, 100.0).unwrap(), "100");
    assert_eq!(format_real(&d, 1.5).unwrap(), "1.5");
    assert_eq!(format_real(&d, 1234567.0).unwrap(), "1.23457e+06");
    assert_eq!(format_real(&d, 0.0001).unwrap(), "0.0001");
    assert_eq!(format_real(&d, 0.00001).unwrap(), "1e-05");
    assert_eq!(normalize(&d, "2.50").unwrap(), "2.5");
    let e = expect_err(normalize(&d, "1001"));
    assert_eq!(e.message, "1001 is outside the valid range for parameter \"test_param\" (0 .. 1000)");
}

#[test]
fn list_join() {
    let sp = def("search_path");
    let vals: Vec<String> = vec!["a".into(), "B".into(), "$user".into()];
    assert_eq!(join_set_values(sp, &vals).unwrap(), "a, \"B\", \"$user\"");
    let vals: Vec<String> = vec!["public".into()];
    assert_eq!(join_set_values(sp, &vals).unwrap(), "public");
    let vals: Vec<String> = vec!["we\"ird".into()];
    assert_eq!(join_set_values(sp, &vals).unwrap(), "\"we\"\"ird\"");
    let vals: Vec<String> = Vec::new();
    assert_eq!(join_set_values(sp, &vals).unwrap(), "");
    // keywords are quoted too (quote_identifier), as PG prints SET search_path = 'user'
    let vals: Vec<String> = vec!["user".into()];
    assert_eq!(join_set_values(sp, &vals).unwrap(), "\"user\"");
    let vals: Vec<String> = vec!["default".into()];
    assert_eq!(join_set_values(sp, &vals).unwrap(), "\"default\"");
}

#[test]
fn scan_edge_cases() {
    // 0x and octal follow strtol base-0 rules; 08 stops after the zero and leaves "8" as a bad unit.
    assert_eq!(parse_int(def("work_mem"), "0x40").unwrap(), 64);
    assert!(matches!(lex_value(def("work_mem"), "08"), Err(Some(_))));
    assert!(matches!(lex_value(def("work_mem"), ".5"), Ok(v) if v == 0.5));
}

mod debug_alias_tests {
    use super::*;

    #[test]
    fn debug_is_a_hidden_spelling_of_debug2() {
        let def = crate::guc_table::GUC_DEFS.iter().find(|d| d.name == "client_min_messages");
        assert_eq!(def.and_then(|d| parse_enum(d, "DEBUG").ok()), Some("debug2"));
    }
}
