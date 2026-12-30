use super::*;
use sqlparser::ast::Ident;

fn offset_expr() -> Option<Box<Expr>> {
    Some(Box::new(Expr::Identifier(Ident::new("n"))))
}

fn message_of(r: Result<()>) -> String {
    match r {
        Ok(()) => String::from("<ok>"),
        Err(e) => e.into_inner().message,
    }
}

#[test]
fn frame_start_unbounded_following_is_rejected() {
    let r = check_frame_shape(&WindowFrameBound::Following(None), Some(&WindowFrameBound::CurrentRow));
    assert_eq!(message_of(r), "frame start cannot be UNBOUNDED FOLLOWING");
}

#[test]
fn frame_end_unbounded_preceding_is_rejected() {
    let r = check_frame_shape(&WindowFrameBound::Preceding(None), Some(&WindowFrameBound::Preceding(None)));
    assert_eq!(message_of(r), "frame end cannot be UNBOUNDED PRECEDING");
}

#[test]
fn following_start_with_current_row_end_is_rejected() {
    let r = check_frame_shape(&WindowFrameBound::Following(offset_expr()), Some(&WindowFrameBound::CurrentRow));
    assert_eq!(message_of(r), "frame starting from following row cannot have preceding rows");
    let single = check_frame_shape(&WindowFrameBound::Following(offset_expr()), None);
    assert_eq!(message_of(single), "frame starting from following row cannot end with current row");
}

#[test]
fn current_start_with_preceding_end_is_rejected() {
    let r = check_frame_shape(&WindowFrameBound::CurrentRow, Some(&WindowFrameBound::Preceding(offset_expr())));
    assert_eq!(message_of(r), "frame starting from current row cannot have preceding rows");
}

#[test]
fn valid_frames_are_accepted() {
    let ok = check_frame_shape(&WindowFrameBound::Preceding(offset_expr()), None);
    assert_eq!(message_of(ok), "<ok>");
    let ok2 = check_frame_shape(&WindowFrameBound::Preceding(None), Some(&WindowFrameBound::Following(None)));
    assert_eq!(message_of(ok2), "<ok>");
}

#[test]
fn range_offset_candidates_follow_in_range_support() {
    let int4 = range_offset_candidates(oids::INT4);
    assert!(int4.contains(&oids::INT8) && int4.contains(&oids::INT4) && int4.contains(&oids::INT2));
    assert_eq!(range_offset_candidates(oids::TIMESTAMPTZ), &[oids::INTERVAL][..]);
    assert_eq!(range_offset_candidates(oids::FLOAT4), &[oids::FLOAT8][..]);
    assert!(range_offset_candidates(oids::TEXT).is_empty());
}

#[test]
fn range_offset_unsupported_column_type_error_text() {
    let r = select_offset_type(oids::TEXT, oids::INT4, &[], &[], "text", "integer", None);
    match r {
        Err(e) => {
            assert_eq!(e.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
            assert_eq!(e.message, "RANGE with offset PRECEDING/FOLLOWING is not supported for column type text");
        }
        Ok(_) => panic!("text ordering must not accept RANGE offsets"),
    }
}

#[test]
fn range_offset_offset_type_mismatch_error_text() {
    let cands = range_offset_candidates(oids::DATE);
    let r = select_offset_type(oids::DATE, oids::INT4, cands, &[false], "date", "integer", None);
    match r {
        Err(e) => {
            assert_eq!(
                e.message,
                "RANGE with offset PRECEDING/FOLLOWING is not supported for column type date and offset type integer"
            );
            assert_eq!(e.hint.as_deref(), Some("Cast the offset value to an appropriate type."));
        }
        Ok(_) => panic!("integer offset must not match a date column"),
    }
}

#[test]
fn range_offset_type_selection() {
    let cands = range_offset_candidates(oids::INT4);
    // Unknown literal: the column type is preferred.
    assert_eq!(
        select_offset_type(oids::INT4, oids::UNKNOWN, cands, &[true, true, true], "integer", "unknown", None)
            .ok(),
        Some(oids::INT4)
    );
    // int2 offset on an int4 column: exact match wins.
    assert_eq!(
        select_offset_type(oids::INT4, oids::INT2, cands, &[true, true, true], "integer", "smallint", None).ok(),
        Some(oids::INT2)
    );
    // int8 offset on an int4 column: only int8 matches implicitly.
    assert_eq!(
        select_offset_type(oids::INT4, oids::INT8, cands, &[true, false, false], "integer", "bigint", None).ok(),
        Some(oids::INT8)
    );
}
