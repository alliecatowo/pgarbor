use super::*;
use crate::oids;

fn ints(v: &[i32]) -> Vec<Datum> {
    v.iter().map(|&x| Datum::Int4(x)).collect()
}
fn arr(dims: Vec<(i32, i32)>, items: &[i32]) -> Array {
    Array { elem: oids::INT4, dims, items: ints(items) }
}
fn sub(i: i32) -> Option<Subscript> {
    Some(Subscript::Index(i))
}
fn sl(lo: Option<i32>, hi: Option<i32>) -> Option<Subscript> {
    Some(Subscript::Slice(lo, hi))
}
fn code(r: Result<Array>) -> &'static str {
    let e = r.expect_err("expected an error");
    match e.sqlstate.code() {
        "22004" => "22004",
        "2202E" => "2202E",
        _ => "other",
    }
}

#[test]
fn fetch_out_of_range_is_null() {
    let a = arr(vec![(3, 1)], &[1, 2, 3]);
    assert_eq!(fetch(&a, &[sub(5)]).unwrap(), Datum::Null);
    assert_eq!(fetch(&a, &[sub(0)]).unwrap(), Datum::Null);
    assert_eq!(fetch(&a, &[sub(2)]).unwrap(), Datum::Int4(2));
}

#[test]
fn fetch_null_subscript_is_null() {
    let a = arr(vec![(3, 1)], &[1, 2, 3]);
    assert_eq!(fetch(&a, &[None]).unwrap(), Datum::Null);
}

#[test]
fn fetch_fewer_subscripts_is_null() {
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    assert_eq!(fetch(&a, &[sub(1)]).unwrap(), Datum::Null);
}

#[test]
fn fetch_2d_element() {
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    assert_eq!(fetch(&a, &[sub(2), sub(1)]).unwrap(), Datum::Int4(3));
}

#[test]
fn fetch_1d_slice() {
    let a = arr(vec![(3, 1)], &[1, 2, 3]);
    let got = fetch(&a, &[sl(Some(2), Some(3))]).unwrap();
    assert_eq!(got, Datum::Array(Box::new(arr(vec![(2, 1)], &[2, 3]))));
}

#[test]
fn fetch_1d_slice_omitted_bounds_and_empty() {
    let a = arr(vec![(3, 1)], &[1, 2, 3]);
    let got = fetch(&a, &[sl(None, Some(2))]).unwrap();
    assert_eq!(got, Datum::Array(Box::new(arr(vec![(2, 1)], &[1, 2]))));
    let empty = fetch(&a, &[sl(Some(5), Some(7))]).unwrap();
    assert_eq!(empty, Datum::Array(Box::new(Array::empty(oids::INT4))));
}

#[test]
fn fetch_2d_slice() {
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    let got = fetch(&a, &[sl(Some(1), Some(1)), sl(Some(1), Some(2))]).unwrap();
    assert_eq!(got, Datum::Array(Box::new(arr(vec![(1, 1), (2, 1)], &[1, 2]))));
}

#[test]
fn scalar_in_slice_mode_means_one_to_i() {
    // 2-D {{1,2},{3,4}}: [2:2][2] in slice mode is [2:2][1:2] = {{3,4}}.
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    let got = fetch(&a, &[sl(Some(2), Some(2)), sub(2)]).unwrap();
    assert_eq!(got, Datum::Array(Box::new(arr(vec![(1, 1), (2, 1)], &[3, 4]))));
}

#[test]
fn assign_beyond_end_fills_nulls() {
    let a = arr(vec![(2, 1)], &[1, 2]);
    let r = assign(Some(&a), oids::INT4, &[sub(4)], Datum::Int4(9)).unwrap();
    assert_eq!(r.dims, vec![(4, 1)]);
    assert_eq!(r.items, vec![Datum::Int4(1), Datum::Int4(2), Datum::Null, Datum::Int4(9)]);
}

#[test]
fn assign_before_start_extends_lower_bound() {
    let a = arr(vec![(2, 3)], &[1, 2]);
    let r = assign(Some(&a), oids::INT4, &[sub(1)], Datum::Int4(9)).unwrap();
    assert_eq!(r.dims, vec![(4, 1)]);
    assert_eq!(r.items, vec![Datum::Int4(9), Datum::Null, Datum::Int4(1), Datum::Int4(2)]);
}

#[test]
fn assign_into_null_array_creates_it_with_lower_bound() {
    let r = assign(None, oids::INT4, &[sub(0)], Datum::Int4(5)).unwrap();
    assert_eq!(r.dims, vec![(1, 0)]);
    assert_eq!(r.items, vec![Datum::Int4(5)]);
}

#[test]
fn assign_null_subscript_is_22004() {
    assert_eq!(code(assign(None, oids::INT4, &[None], Datum::Int4(1))), "22004");
}

#[test]
fn assign_2d_out_of_range_is_2202e() {
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    assert_eq!(code(assign(Some(&a), oids::INT4, &[sub(3), sub(1)], Datum::Int4(9))), "2202E");
}

#[test]
fn assign_wrong_subscript_count_is_2202e() {
    let a = arr(vec![(2, 1)], &[1, 2]);
    assert_eq!(code(assign(Some(&a), oids::INT4, &[sub(1), sub(1)], Datum::Int4(9))), "2202E");
}

#[test]
fn assign_2d_element() {
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    let r = assign(Some(&a), oids::INT4, &[sub(2), sub(2)], Datum::Int4(9)).unwrap();
    assert_eq!(r.items, ints(&[1, 2, 3, 9]));
}

#[test]
fn assign_1d_slice_replaces_range() {
    let a = arr(vec![(4, 1)], &[1, 2, 3, 4]);
    let src = Datum::Array(Box::new(arr(vec![(2, 1)], &[7, 8])));
    let r = assign(Some(&a), oids::INT4, &[sl(Some(2), Some(3))], src).unwrap();
    assert_eq!(r.items, ints(&[1, 7, 8, 4]));
}

#[test]
fn assign_null_slice_value_leaves_array_unchanged() {
    let a = arr(vec![(2, 1)], &[1, 2]);
    let r = assign(Some(&a), oids::INT4, &[sl(Some(1), Some(1))], Datum::Null).unwrap();
    assert_eq!(r, a);
}

#[test]
fn assign_2d_slice_replaces_block() {
    let a = arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]);
    let src = Datum::Array(Box::new(arr(vec![(1, 1), (2, 1)], &[9, 9])));
    let r = assign(Some(&a), oids::INT4, &[sl(Some(1), Some(1)), sl(Some(1), Some(2))], src).unwrap();
    assert_eq!(r.items, ints(&[9, 9, 3, 4]));
}

#[test]
fn assign_slice_into_null_requires_both_bounds() {
    let src = Datum::Array(Box::new(arr(vec![(2, 1)], &[7, 8])));
    assert_eq!(code(assign(None, oids::INT4, &[sl(None, Some(2))], src.clone())), "2202E");
    let r = assign(None, oids::INT4, &[sl(Some(1), Some(2))], src).unwrap();
    assert_eq!(r.dims, vec![(2, 1)]);
    assert_eq!(r.items, ints(&[7, 8]));
}

#[test]
fn assign_slice_source_too_small() {
    let a = arr(vec![(4, 1)], &[1, 2, 3, 4]);
    let src = Datum::Array(Box::new(arr(vec![(1, 1)], &[7])));
    assert_eq!(code(assign(Some(&a), oids::INT4, &[sl(Some(1), Some(2))], src)), "2202E");
}

#[test]
fn construct_scalars_is_1d() {
    let r = construct(oids::INT4, ints(&[1, 2]), false).unwrap();
    assert_eq!(r, arr(vec![(2, 1)], &[1, 2]));
    assert_eq!(construct(oids::INT4, vec![], false).unwrap(), Array::empty(oids::INT4));
}

#[test]
fn construct_nested_is_2d() {
    let items = vec![
        Datum::Array(Box::new(arr(vec![(2, 1)], &[1, 2]))),
        Datum::Array(Box::new(arr(vec![(2, 1)], &[3, 4]))),
    ];
    let r = construct(oids::INT4, items, true).unwrap();
    assert_eq!(r, arr(vec![(2, 1), (2, 1)], &[1, 2, 3, 4]));
}

#[test]
fn construct_mismatched_sub_arrays_is_2202e() {
    let items = vec![
        Datum::Array(Box::new(arr(vec![(2, 1)], &[1, 2]))),
        Datum::Array(Box::new(arr(vec![(1, 1)], &[3]))),
    ];
    let e = construct(oids::INT4, items, true).expect_err("expected 2202E");
    assert_eq!(e.sqlstate.code(), "2202E");
    assert_eq!(
        e.message,
        "multidimensional arrays must have array expressions with matching dimensions"
    );
}

#[test]
fn construct_skips_empty_and_null_sub_arrays_when_all_empty() {
    let items = vec![Datum::Null, Datum::Array(Box::new(Array::empty(oids::INT4)))];
    assert_eq!(construct(oids::INT4, items, true).unwrap(), Array::empty(oids::INT4));
}

#[test]
fn construct_mixing_empty_and_nonempty_is_2202e() {
    let items = vec![Datum::Null, Datum::Array(Box::new(arr(vec![(1, 1)], &[3])))];
    let e = construct(oids::INT4, items, true).expect_err("expected 2202E");
    assert_eq!(e.sqlstate.code(), "2202E");
}
