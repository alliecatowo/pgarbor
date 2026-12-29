use super::*;
use crate::context::{IoConfig, TestSession};

/// Run one aggregate over `rows` (each row = the aggregated argument values) and finalize it.
fn run(agg_oid: Oid, arg_types: Vec<TypeId>, rows: Vec<Vec<Datum>>) -> Result<Datum> {
    let env = registry::builtin_env();
    let io = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env,
        io: &io,
        session: &session,
        arg_types: &arg_types,
        result_type: TypeId::UNKNOWN,
        collation: 0,
    };
    let spec = AggSpec { agg_oid, arg_types: arg_types.clone(), result_type: TypeId::UNKNOWN, direct_args: vec![], sort_orders: Vec::new() };
    let mut st = crate::agg::make_aggregate(&spec, &ctx)?;
    for row in &rows {
        st.transition(row, &ctx)?;
    }
    st.finalize(&ctx)
}

fn int_arr(elem: Oid, dims: Vec<(i32, i32)>, items: Vec<Datum>) -> Datum {
    Datum::array(Array { elem, dims, items })
}

#[test]
fn array_agg_keeps_nulls() {
    let got = run(2335, vec![TypeId::INT4], vec![vec![Datum::Null]]).unwrap();
    assert_eq!(got, int_arr(oids::INT4, vec![(1, 1)], vec![Datum::Null]));
}

#[test]
fn array_agg_zero_rows_is_null() {
    assert_eq!(run(2335, vec![TypeId::INT4], vec![]).unwrap(), Datum::Null);
}

#[test]
fn array_agg_of_arrays_builds_two_dimensions() {
    let a = Datum::array(Array { elem: oids::INT4, dims: vec![(2, 1)], items: vec![Datum::Int4(1), Datum::Int4(2)] });
    let b = Datum::array(Array { elem: oids::INT4, dims: vec![(2, 1)], items: vec![Datum::Int4(3), Datum::Int4(4)] });
    let got = run(4053, vec![TypeId::INT4_ARRAY], vec![vec![a], vec![b]]).unwrap();
    let want = int_arr(
        oids::INT4,
        vec![(2, 1), (2, 1)],
        vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3), Datum::Int4(4)],
    );
    assert_eq!(got, want);
}

#[test]
fn array_agg_of_arrays_rejects_mismatched_dims() {
    let a = Datum::array(Array { elem: oids::INT4, dims: vec![(1, 1)], items: vec![Datum::Int4(1)] });
    let b = Datum::array(Array { elem: oids::INT4, dims: vec![(2, 1)], items: vec![Datum::Int4(2), Datum::Int4(3)] });
    let err = run(4053, vec![TypeId::INT4_ARRAY], vec![vec![a], vec![b]]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::ARRAY_SUBSCRIPT_ERROR);
    assert_eq!(err.message, "cannot accumulate arrays of different dimensionality");
}

#[test]
fn array_agg_of_null_array_is_22004() {
    let err = run(4053, vec![TypeId::INT4_ARRAY], vec![vec![Datum::Null]]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::NULL_VALUE_NOT_ALLOWED);
    assert_eq!(err.message, "cannot accumulate null arrays");
}

#[test]
fn string_agg_skips_nulls_and_places_delimiter_before_values() {
    let t = |s: &str| Datum::Text(s.to_string());
    let rows = vec![
        vec![t("a"), t(",")],
        vec![Datum::Null, t(",")],
        vec![t("b"), t(",")],
        vec![t("c"), Datum::Null],
    ];
    assert_eq!(run(3538, vec![TypeId::TEXT, TypeId::TEXT], rows).unwrap(), Datum::Text("a,bc".into()));
}

#[test]
fn string_agg_all_nulls_is_null() {
    let rows = vec![vec![Datum::Null, Datum::Text(",".into())]];
    assert_eq!(run(3538, vec![TypeId::TEXT, TypeId::TEXT], rows).unwrap(), Datum::Null);
}

#[test]
fn bytea_string_agg_joins_with_delimiter() {
    let rows = vec![
        vec![Datum::Bytea(vec![1]), Datum::Bytea(vec![0])],
        vec![Datum::Bytea(vec![2]), Datum::Bytea(vec![0])],
    ];
    let got = run(3545, vec![TypeId::BYTEA, TypeId::BYTEA], rows).unwrap();
    assert_eq!(got, Datum::Bytea(vec![1, 0, 2]));
}

#[test]
fn json_agg_null_is_array_with_null() {
    let got = run(3175, vec![TypeId::INT4], vec![vec![Datum::Null]]).unwrap();
    assert_eq!(got, Datum::Json("[null]".into()));
}

#[test]
fn json_agg_strict_all_nulls_is_empty_array() {
    let got = run(6276, vec![TypeId::INT4], vec![vec![Datum::Null]]).unwrap();
    assert_eq!(got, Datum::Json("[]".into()));
}

#[test]
fn json_agg_zero_rows_is_null() {
    assert_eq!(run(3175, vec![TypeId::INT4], vec![]).unwrap(), Datum::Null);
}

#[test]
fn jsonb_agg_strict_all_nulls_is_empty_array() {
    let got = run(6284, vec![TypeId::INT4], vec![vec![Datum::Null]]).unwrap();
    assert_eq!(got, Datum::Jsonb(Jsonb::Array(vec![])));
}

#[test]
fn json_object_agg_keeps_duplicate_keys() {
    let rows = vec![
        vec![Datum::Text("a".into()), Datum::Int4(1)],
        vec![Datum::Text("a".into()), Datum::Int4(2)],
    ];
    let got = run(3197, vec![TypeId::TEXT, TypeId::INT4], rows).unwrap();
    assert_eq!(got, Datum::Json("{ \"a\" : 1, \"a\" : 2 }".into()));
}

#[test]
fn json_object_agg_null_key_is_22004() {
    let err = run(3197, vec![TypeId::TEXT, TypeId::INT4], vec![vec![Datum::Null, Datum::Int4(1)]]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::NULL_VALUE_NOT_ALLOWED);
    assert_eq!(err.message, "null value not allowed for object key");
}

#[test]
fn json_object_agg_strict_all_null_values_is_double_space_object() {
    let rows = vec![vec![Datum::Text("a".into()), Datum::Null]];
    let got = run(6280, vec![TypeId::TEXT, TypeId::INT4], rows).unwrap();
    assert_eq!(got, Datum::Json("{  }".into()));
}

#[test]
fn json_object_agg_unique_rejects_duplicate_key() {
    let rows = vec![
        vec![Datum::Text("a".into()), Datum::Int4(1)],
        vec![Datum::Text("a".into()), Datum::Int4(2)],
    ];
    let err = run(6281, vec![TypeId::TEXT, TypeId::INT4], rows).unwrap_err();
    assert_eq!(err.sqlstate, DUPLICATE_JSON_OBJECT_KEY_VALUE);
    assert_eq!(err.message, "duplicate JSON object key value: \"a\"");
}

#[test]
fn jsonb_object_agg_null_key_is_22023() {
    let err = run(3270, vec![TypeId::TEXT, TypeId::INT4], vec![vec![Datum::Null, Datum::Int4(1)]]).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(err.message, "field name must not be null");
}

#[test]
fn jsonb_object_agg_last_duplicate_wins() {
    let rows = vec![
        vec![Datum::Text("a".into()), Datum::Text("x".into())],
        vec![Datum::Text("a".into()), Datum::Text("y".into())],
    ];
    let got = run(3270, vec![TypeId::TEXT, TypeId::TEXT], rows).unwrap();
    assert_eq!(got, Datum::Jsonb(Jsonb::Object(vec![("a".into(), Jsonb::String("y".into()))])));
}

#[test]
fn jsonb_object_agg_zero_rows_is_null() {
    assert_eq!(run(3270, vec![TypeId::TEXT, TypeId::TEXT], vec![]).unwrap(), Datum::Null);
}

#[test]
fn decode_json_string_inverts_escape_json() {
    let original = "a\"b\\c\nd\u{01}";
    let quoted = crate::json::parse::escape_json(original);
    assert_eq!(decode_json_string(&quoted), original);
}
