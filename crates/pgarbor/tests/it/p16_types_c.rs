//! Type casts, input errors and column names found by comparing with PostgreSQL 18.6.
use crate::support::{seen, session};
use pgarbor::{Database, FormatCode, StatementResult};

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (sql, expected) in cases {
        assert_eq!(&seen(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn text_casts_to_xml_and_record_out() {
    check(&[
        ("SELECT ('1'::text::xml)::text", "1"),
        ("SELECT ('<a> </a>'::varchar::xml)::text", "<a> </a>"),
        ("SELECT ('<a'::text::xml)::text", "2200N invalid XML content"),
        ("SELECT record_out(row(1,'a b',null))::text", "(1,\"a b\",)"),
    ]);
}

#[test]
fn minmax_needs_a_comparison_function() {
    check(&[
        ("SELECT greatest('(1,2)'::point,'(1,2)'::point)", "42883 could not identify a comparison function for type point"),
        ("SELECT least('<a/>'::xml)", "42883 could not identify a comparison function for type xml"),
        ("SELECT greatest(1,2)", "2"),
    ]);
}

#[test]
fn cast_columns_take_the_written_type_name() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let sql = "SELECT '{1}'::_int4, '1'::int2vector, '1'::oidvector, '{1}'::int[], '{1}'::integer array";
    let output = s.simple_query(sql).expect("query");
    let StatementResult::Rows { columns, .. } = &output[0].result else { panic!("expected rows") };
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["_int4", "int2vector", "oidvector", "int4", "int4"]);
}

#[test]
fn binary_parameters_that_are_short_or_long() {
    use pgarbor_types::oids;
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let mut bind = |sql: &str, ty: u32, bytes: Vec<u8>| {
        s.parse("", sql, &[ty]).expect("parse");
        let bound = s.bind("", "", &[FormatCode::Binary], &[Some(bytes)], &[]);
        let error = bound.expect_err("rejected");
        s.sync().expect("sync");
        format!("{} {}", error.sqlstate.code(), error.message)
    };
    let short = "08P01 insufficient data left in message";
    let long = "22P03 incorrect binary data format in bind parameter 1";
    assert_eq!(bind("SELECT $1", oids::INT4, vec![0; 3]), short);
    assert_eq!(bind("SELECT $1", oids::INT4, vec![0; 5]), long);
    assert_eq!(bind("SELECT $1", oids::BOOL, vec![]), "08P01 no data left in message");
}

#[test]
fn binary_parameters_of_structured_types() {
    use pgarbor_types::oids;
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let ints = |values: &[i32]| values.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<u8>>();
    let mut bind = |ty: u32, bytes: Vec<u8>| {
        s.parse("", "SELECT $1", &[ty]).expect("parse");
        let bound = s.bind("", "", &[FormatCode::Binary], &[Some(bytes)], &[]);
        let seen = bound.err().map(|e| format!("{} {}", e.sqlstate.code(), e.message));
        s.sync().expect("sync");
        seen.unwrap_or_default()
    };
    // int4[] whose one element has five bytes.
    let mut array = ints(&[1, 0, 23, 1, 1, 5]);
    array.extend([0; 5]);
    assert_eq!(bind(oids::INT4_ARRAY, array), "22P03 improper binary format in array element 1");
    // An empty int2vector is an array with no dimensions, which PG refuses.
    assert_eq!(bind(oids::INT2VECTOR, ints(&[1, 0, 21, 0, 0])), "22P03 invalid int2vector data");
    assert_eq!(bind(2970, ints(&[1])), "08P01 insufficient data left in message");
    let mut snapshot = ints(&[1]);
    snapshot.extend([5u64, 1, 5].iter().flat_map(|v| v.to_be_bytes()));
    assert_eq!(bind(5038, snapshot), "22P03 invalid external pg_snapshot data");
}

#[test]
fn ceil_and_position_are_named_as_the_grammar_reads_them() {
    check(&[
        ("SELECT ceil(true)", "42883 function ceil(boolean) does not exist"),
        ("SELECT position('a')", "42601 syntax error at or near \")\""),
        ("SELECT position('a', 'b')", "42601 syntax error at or near \",\""),
        ("SELECT position('a' IN 'ba')", "2"),
    ]);
}

#[test]
fn a_third_numeric_modifier_is_an_invalid_modifier() {
    check(&[
        ("SELECT 1::numeric(4,2,1)", "22023 invalid NUMERIC type modifier"),
        ("CREATE TABLE t(a decimal(4, -2, 1))", "22023 invalid NUMERIC type modifier"),
    ]);
}

#[test]
fn input_errors_name_what_postgresql_names() {
    check(&[
        ("SELECT ' 1e400  '::float8", "22003 \"1e400\" is out of range for type double precision"),
        ("SELECT '([1,5)'::int4range", "22P02 invalid input syntax for type integer: \"[1\""),
        ("SELECT 'pu\"\"x'::regclass", "42P01 relation \"pu\"\"x\" does not exist"),
    ]);
}

#[test]
fn jsonpath_words_and_regoperator_arguments() {
    check(&[
        ("SELECT 'x'::jsonpath", "42601 syntax error at end of jsonpath input"),
        ("SELECT 'x '::jsonpath", "42601 syntax error at or near \" \" of jsonpath input"),
        ("SELECT '+(x)'::regoperator", "42704 type \"x\" does not exist"),
        ("SELECT '+()'::regoperator", "54023 too many arguments"),
    ]);
}
