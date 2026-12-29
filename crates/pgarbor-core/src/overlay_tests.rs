//! Unit tests for [`super::Overlay`] and merge iterators.

use super::*;

fn snap(o: &Overlay) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    o.as_map().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn kv(k: &[u8], v: &[u8]) -> (Vec<u8>, Vec<u8>) {
    (k.to_vec(), v.to_vec())
}

fn base_of(pairs: &[(&str, &str)]) -> KvIter<'static> {
    let v: Vec<Result<(Vec<u8>, Vec<u8>)>> = pairs
        .iter()
        .map(|(k, v)| Ok((k.as_bytes().to_vec(), v.as_bytes().to_vec())))
        .collect();
    Box::new(v.into_iter())
}

fn collect_ok(it: KvIter<'_>) -> Vec<(String, String)> {
    it.map(|r| {
        let (k, v) = r.expect("no base error expected");
        (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap())
    })
    .collect()
}

fn s(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn put_delete_get() {
    let mut o = Overlay::new();
    assert_eq!(o.get(b"a"), None);
    o.put(b"a", b"1").unwrap();
    assert_eq!(o.get(b"a"), Some(Some(&b"1"[..])));
    o.delete(b"a").unwrap();
    assert_eq!(o.get(b"a"), Some(None));
    assert_eq!(o.len(), 1);
    assert_eq!(o.bytes(), 1); // tombstone counts its key only
    o.put(b"a", b"xx").unwrap();
    assert_eq!(o.bytes(), 3);
    o.put(b"b", b"zz").unwrap();
    assert_eq!(o.bytes(), 6);
    o.put(b"a", b"y").unwrap();
    assert_eq!(o.bytes(), 5);
    o.delete(b"b").unwrap();
    assert_eq!(o.bytes(), 3);
}

#[test]
fn rollback_restores_absent_tombstone_and_value_across_nested_marks() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    o.put(b"a", b"1").unwrap();
    let m0 = o.mark(); // 1
    o.put(b"a", b"2").unwrap();
    o.delete(b"b").unwrap();
    let m1 = o.mark(); // 3
    o.put(b"b", b"5").unwrap();
    o.put(b"c", b"6").unwrap();
    o.delete(b"a").unwrap();
    let m2 = o.mark(); // 6
    o.put(b"a", b"9").unwrap();
    o.put(b"b", b"7").unwrap();
    assert_eq!(o.mark(), 8);

    o.rollback_to(m2).unwrap();
    assert_eq!(
        snap(&o),
        vec![
            (b"a".to_vec(), None),
            (b"b".to_vec(), Some(b"5".to_vec())),
            (b"c".to_vec(), Some(b"6".to_vec())),
        ]
    );
    assert_eq!(o.mark(), m2);

    o.rollback_to(m1).unwrap();
    assert_eq!(snap(&o), vec![(b"a".to_vec(), Some(b"2".to_vec())), (b"b".to_vec(), None)]);
    assert_eq!(o.bytes(), 2 + 1);

    o.rollback_to(m0).unwrap();
    assert_eq!(snap(&o), vec![(b"a".to_vec(), Some(b"1".to_vec()))]);
    assert_eq!(o.bytes(), 2);

    o.rollback_to(0).unwrap();
    assert!(o.is_empty());
    assert_eq!(o.bytes(), 0);
    assert!(o.is_logging());
}

#[test]
fn rollback_beyond_log_is_internal_error() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    o.put(b"a", b"1").unwrap();
    let err = o.rollback_to(5).unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(snap(&o), vec![(b"a".to_vec(), Some(b"1".to_vec()))]);
}

#[test]
fn put_unlogged_survives_rollback() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    let m = o.mark();
    o.put_unlogged(b"seq", b"7").unwrap();
    o.put(b"x", b"1").unwrap();
    assert_eq!(o.mark(), m + 1);
    o.rollback_to(m).unwrap();
    assert_eq!(snap(&o), vec![(b"seq".to_vec(), Some(b"7".to_vec()))]);
}

#[test]
fn set_logging_off_clears_undo() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    o.put(b"a", b"1").unwrap();
    assert_eq!(o.mark(), 1);
    o.set_logging(false).unwrap();
    assert!(!o.is_logging());
    assert_eq!(o.mark(), 0);
    o.put(b"b", b"2").unwrap();
    assert_eq!(o.mark(), 0);
    assert_eq!(o.len(), 2);
}

#[test]
fn range_bounds_and_inverted_guard() {
    let mut o = Overlay::new();
    o.put(b"a", b"1").unwrap();
    o.delete(b"b").unwrap();
    o.put(b"c", b"3").unwrap();
    o.put(b"e", b"5").unwrap();
    let got: Vec<(Vec<u8>, Option<Vec<u8>>)> = o
        .range(Bound::Included(b"b"), Bound::Excluded(b"e"))
        .unwrap()
        .map(|(k, v)| (k.to_vec(), v.map(|x| x.to_vec())))
        .collect();
    assert_eq!(got, vec![(b"b".to_vec(), None), (b"c".to_vec(), Some(b"3".to_vec()))]);
    assert_eq!(o.range(Bound::Unbounded, Bound::Unbounded).unwrap().count(), 4);
    assert_eq!(o.range(Bound::Included(b"z"), Bound::Included(b"a")).unwrap().count(), 0);
    assert_eq!(o.range(Bound::Excluded(b"c"), Bound::Excluded(b"c")).unwrap().count(), 0);
    assert_eq!(o.range(Bound::Included(b"c"), Bound::Excluded(b"c")).unwrap().count(), 0);
    assert_eq!(o.range(Bound::Included(b"c"), Bound::Included(b"c")).unwrap().count(), 1);
}

#[test]
fn to_batch_copies_entries() {
    let mut o = Overlay::new();
    o.put(b"a", b"1").unwrap();
    o.delete(b"b").unwrap();
    let b = o.to_batch().unwrap();
    assert_eq!(b.len(), 2);
    assert_eq!(b.get(b"a"), Some(Some(&b"1"[..])));
    assert_eq!(b.get(b"b"), Some(None));
}

#[test]
fn merge_unbounded_overlay_precedence_and_tombstones() {
    let mut o = Overlay::new();
    o.put(b"bb", b"x").unwrap();
    o.delete(b"b").unwrap();
    o.put(b"d", b"4").unwrap();
    let got = collect_ok(
        merge_scan(base_of(&[("a", "1"), ("b", "2"), ("c", "3")]), &o, Bound::Unbounded, Bound::Unbounded)
            .unwrap(),
    );
    assert_eq!(got, s(&[("a", "1"), ("bb", "x"), ("c", "3"), ("d", "4")]));
}

#[test]
fn merge_overlay_value_overrides_base_same_key() {
    let mut o = Overlay::new();
    o.put(b"b", b"new").unwrap();
    let got = collect_ok(
        merge_scan(base_of(&[("a", "1"), ("b", "2")]), &o, Bound::Unbounded, Bound::Unbounded).unwrap(),
    );
    assert_eq!(got, s(&[("a", "1"), ("b", "new")]));
}

#[test]
fn merge_bounded_range() {
    let mut o = Overlay::new();
    o.put(b"bb", b"x").unwrap();
    o.delete(b"b").unwrap();
    o.put(b"c", b"9").unwrap();
    o.put(b"d", b"4").unwrap();
    // base was opened with the same bounds [b, c)
    let got = collect_ok(
        merge_scan(base_of(&[("b", "2")]), &o, Bound::Included(b"b"), Bound::Excluded(b"c")).unwrap(),
    );
    assert_eq!(got, s(&[("bb", "x")]));

    let mut o2 = Overlay::new();
    o2.put(b"c", b"9").unwrap();
    let got = collect_ok(
        merge_scan(base_of(&[("c", "3")]), &o2, Bound::Excluded(b"b"), Bound::Included(b"c")).unwrap(),
    );
    assert_eq!(got, s(&[("c", "9")]));
}

#[test]
fn merge_inverted_range_is_empty() {
    let mut o = Overlay::new();
    o.put(b"a", b"1").unwrap();
    let got = collect_ok(merge_scan(base_of(&[]), &o, Bound::Included(b"z"), Bound::Included(b"a")).unwrap());
    assert!(got.is_empty());
    let got = collect_ok(merge_scan(base_of(&[]), &o, Bound::Excluded(b"a"), Bound::Excluded(b"a")).unwrap());
    assert!(got.is_empty());
}

#[test]
fn merge_base_error_propagates_once_then_fuses() {
    let mut o = Overlay::new();
    o.put(b"b", b"x").unwrap();
    let base: KvIter<'static> = Box::new(
        vec![Ok(kv(b"a", b"1")), Err(PgError::internal("boom")), Ok(kv(b"c", b"3"))].into_iter(),
    );
    let mut it = merge_scan(base, &o, Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(it.next().unwrap().unwrap(), kv(b"a", b"1"));
    let err = it.next().unwrap().unwrap_err();
    assert_eq!(err.message, "boom");
    assert!(it.next().is_none());
    assert!(it.next().is_none());
}

#[test]
fn unlogged_writes_are_visible_through_open_views() {
    let mut o = Overlay::new();
    o.put_unlogged(b"seq", b"1").unwrap();
    let view = o.open_view();
    o.put_unlogged(b"seq", b"2").unwrap();
    assert_eq!(o.view_get(&view, b"seq"), Some(Some(b"2".to_vec())));
}

#[test]
fn views_know_which_keys_were_written_and_not_rolled_back() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    o.put(b"old", b"1").unwrap();
    let view = o.open_view();
    assert!(!view.written(b"old"));
    let mark = o.mark();
    o.put(b"old", b"1").unwrap();
    o.delete(b"gone").unwrap();
    assert!(view.written(b"old") && view.written(b"gone"));
    o.rollback_to(mark).unwrap();
    assert!(!view.written(b"old") && !view.written(b"gone"));
    o.put(b"old", b"2").unwrap();
    let mark = o.mark();
    o.put(b"old", b"3").unwrap();
    o.rollback_to(mark).unwrap();
    assert!(view.written(b"old"));
}

#[test]
fn views_keep_their_contents_across_rollback_and_clear() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    o.put(b"kept", b"1").unwrap();
    let mark = o.mark();
    o.put(b"kept", b"2").unwrap();
    o.put(b"new", b"3").unwrap();
    let view = o.open_view();
    o.rollback_to(mark).unwrap();
    assert_eq!(o.view_get(&view, b"kept"), Some(Some(b"2".to_vec())));
    assert_eq!(o.view_get(&view, b"new"), Some(Some(b"3".to_vec())));
    o.clear();
    assert_eq!(o.view_get(&view, b"kept"), Some(Some(b"2".to_vec())));
}

#[test]
fn merge_rev_matches_reversed_forward_merge_across_bounds_and_overlays() {
    let base_pairs = [("a", "1"), ("b", "2"), ("c", "3"), ("e", "5"), ("g", "7")];
    let mut o = Overlay::new();
    o.put(b"bb", b"x").unwrap();
    o.delete(b"b").unwrap();
    o.put(b"c", b"new").unwrap();
    o.delete(b"d").unwrap(); // tombstone for key absent in base
    o.put(b"g", b"latest").unwrap();
    o.put(b"h", b"8").unwrap();
    o.delete(b"a").unwrap();

    let probes: [&[u8]; 10] = [b"", b"a", b"b", b"bb", b"c", b"d", b"e", b"g", b"h", b"z"];
    let mut bounds: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
    for p in probes {
        bounds.push(Bound::Included(p));
        bounds.push(Bound::Excluded(p));
    }
    let in_bounds = |k: &[u8], lo: Bound<&[u8]>, hi: Bound<&[u8]>| {
        let ok_lo = match lo {
            Bound::Unbounded => true,
            Bound::Included(l) => k >= l,
            Bound::Excluded(l) => k > l,
        };
        let ok_hi = match hi {
            Bound::Unbounded => true,
            Bound::Included(h) => k <= h,
            Bound::Excluded(h) => k < h,
        };
        ok_lo && ok_hi
    };
    for lo in &bounds {
        for hi in &bounds {
            let fwd_base: Vec<Result<(Vec<u8>, Vec<u8>)>> = base_pairs
                .iter()
                .filter(|(k, _)| in_bounds(k.as_bytes(), *lo, *hi))
                .map(|(k, v)| Ok(kv(k.as_bytes(), v.as_bytes())))
                .collect();
            let mut rev_base = fwd_base.clone();
            rev_base.reverse();
            let mut expected = collect_ok(merge_scan(Box::new(fwd_base.into_iter()), &o, *lo, *hi).unwrap());
            expected.reverse();
            let got = collect_ok(merge_scan_rev(Box::new(rev_base.into_iter()), &o, *lo, *hi).unwrap());
            assert_eq!(got, expected, "lo={lo:?} hi={hi:?}");
        }
    }
}

#[test]
fn merge_rev_base_error_propagates_once_then_fuses() {
    let mut o = Overlay::new();
    o.put(b"b", b"x").unwrap();
    let base: KvIter<'static> = Box::new(
        vec![Ok(kv(b"c", b"3")), Err(PgError::internal("boom")), Ok(kv(b"a", b"1"))].into_iter(),
    );
    let mut it = merge_scan_rev(base, &o, Bound::Unbounded, Bound::Unbounded).unwrap();
    assert_eq!(it.next().unwrap().unwrap(), kv(b"c", b"3"));
    let err = it.next().unwrap().unwrap_err();
    assert_eq!(err.message, "boom");
    assert!(it.next().is_none());
    assert!(it.next().is_none());
}

#[test]
fn range_deletes_and_sorted_runs_in_get_scans_and_views() {
    let mut o = Overlay::new();
    assert!(o.is_empty());
    o.delete_range(b"b", b"e").unwrap();
    assert!(!o.is_empty());
    assert_eq!(o.get(b"a"), None);
    assert_eq!(o.get(b"b"), Some(None));
    assert_eq!(o.get(b"d"), Some(None));
    assert_eq!(o.get(b"e"), None);

    // Fresh sorted run written after range_delete overrides deleted range.
    o.put_sorted_fresh(vec![
        (b"c".to_vec(), b"run-c".to_vec()),
        (b"d".to_vec(), b"run-d".to_vec()),
    ])
    .unwrap();
    assert_eq!(o.get(b"c"), Some(Some(&b"run-c"[..])));
    assert_eq!(o.get(b"b"), Some(None));

    let view = o.open_view();
    // Post-view point override updates map, while view preserves run-c and range-delete on b.
    o.put(b"c", b"new-c").unwrap();
    o.put(b"b", b"new-b").unwrap();
    assert_eq!(o.get(b"c"), Some(Some(&b"new-c"[..])));
    assert_eq!(o.view_get(&view, b"c"), Some(Some(b"run-c".to_vec())));
    assert_eq!(o.view_get(&view, b"b"), Some(None));

    let base = [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4"), ("e", "5")];
    let view_items = o.view_scan(&view, base_of(&base), Bound::Unbounded, Bound::Unbounded, 100).unwrap();
    let view_str: Vec<(String, String)> = view_items
        .into_iter()
        .map(|(k, v)| (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap()))
        .collect();
    assert_eq!(view_str, s(&[("a", "1"), ("c", "run-c"), ("d", "run-d"), ("e", "5")]));
    drop(view);

    let fwd = collect_ok(merge_scan(base_of(&base), &o, Bound::Unbounded, Bound::Unbounded).unwrap());
    assert_eq!(fwd, s(&[("a", "1"), ("b", "new-b"), ("c", "new-c"), ("d", "run-d"), ("e", "5")]));
    let mut rev = collect_ok(merge_scan_rev(base_of(&[("e", "5"), ("d", "4"), ("c", "3"), ("b", "2"), ("a", "1")]), &o, Bound::Unbounded, Bound::Unbounded).unwrap());
    rev.reverse();
    assert_eq!(rev, fwd);

    // Second range_delete clears overlapping map + sorted_runs entries.
    o.delete_range(b"b", b"d").unwrap();
    assert_eq!(o.get(b"b"), Some(None));
    assert_eq!(o.get(b"c"), Some(None));
    assert_eq!(o.get(b"d"), Some(Some(&b"run-d"[..])));

    let batch = o.to_batch().unwrap();
    assert!(!batch.is_empty());
    assert_eq!(batch.range_deletes().len(), 1);
    assert_eq!(batch.sorted_runs().len(), 1);
}

#[test]
fn logged_sorted_runs_rollback_in_o1_and_preserve_views() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    o.put(b"meta", b"1").unwrap();
    let m0 = o.mark();
    o.put_sorted_fresh(vec![
        (b"r1".to_vec(), b"v1".to_vec()),
        (b"r2".to_vec(), b"v2".to_vec()),
        (b"r3".to_vec(), b"v3".to_vec()),
    ])
    .unwrap();
    assert_eq!(o.mark(), m0 + 1, "sorted run pushes one sentinel undo record");
    assert!(o.as_map().len() == 1, "sorted run must stay out of BTreeMap");
    assert_eq!(o.sorted_runs().len(), 1);
    assert_eq!(o.get(b"r2"), Some(Some(&b"v2"[..])));

    let m1 = o.mark();
    // Point override on top of a logged sorted run, then rollback to m1 restores run value.
    o.put(b"r2", b"override").unwrap();
    assert_eq!(o.get(b"r2"), Some(Some(&b"override"[..])));
    o.rollback_to(m1).unwrap();
    assert_eq!(o.get(b"r2"), Some(Some(&b"v2"[..])));
    assert_eq!(o.sorted_runs().len(), 1);

    // ReadView opened after the run still sees its rows after rollback past m0.
    let view = o.open_view();
    o.rollback_to(m0).unwrap();
    assert!(o.sorted_runs().is_empty());
    assert_eq!(o.get(b"r1"), None);
    assert_eq!(o.get(b"meta"), Some(Some(&b"1"[..])));
    assert_eq!(o.view_get(&view, b"r1"), Some(Some(b"v1".to_vec())));
    assert_eq!(o.view_get(&view, b"r3"), Some(Some(b"v3".to_vec())));
    drop(view);

    // Fixed and packed runs also undo cleanly without expanding into map.
    let m2 = o.mark();
    o.put_sorted_fixed(2, 1, b"k1ak2bk3c".to_vec()).unwrap();
    o.put_sorted_packed(vec![0, 2, 4], vec![0, 1, 2], b"x1x2".to_vec(), b"yz".to_vec()).unwrap();
    assert_eq!(o.sorted_runs().len(), 2);
    assert_eq!(o.mark(), m2 + 2);
    let bytes_before = o.bytes();
    assert!(bytes_before > 5);
    o.rollback_to(m2).unwrap();
    assert!(o.sorted_runs().is_empty());
    assert_eq!(o.bytes(), 5);
}

#[test]
fn take_committed_parts_moves_and_strips_private_keys() {
    let mut o = Overlay::new();
    o.put(b"pub", b"1").unwrap();
    o.put_private(b"priv", b"secret").unwrap();
    o.put_sorted_fixed(1, 1, b"a1b2".to_vec()).unwrap();
    let (map, rd, runs) = o.take_committed_parts();
    assert_eq!(map.get(&b"pub"[..]), Some(&Some(b"1".to_vec())));
    assert!(!map.contains_key(&b"priv"[..]));
    assert!(rd.is_empty());
    assert_eq!(runs.len(), 1);
    assert!(o.is_empty());
    assert_eq!(o.bytes(), 0);
}

#[test]
fn normal_put_clears_private_marker_and_clear_preserves_sorted_runs_for_views() {
    let mut o = Overlay::new();
    o.set_logging(true).unwrap();
    let m0 = o.mark();
    o.put_private(b"k", b"priv").unwrap();
    assert!(o.is_private(b"k"));
    o.rollback_to(m0).unwrap();
    o.put(b"k", b"pub").unwrap();
    assert!(!o.is_private(b"k"));
    assert_eq!(o.committed_entries().get(&b"k"[..]), Some(&Some(b"pub".to_vec())));

    let mut o2 = Overlay::new();
    o2.put_sorted_fresh(vec![(b"r1".to_vec(), b"v1".to_vec())]).unwrap();
    let v = o2.open_view();
    o2.forget_all();
    assert!(o2.sorted_runs().is_empty());
    assert_eq!(o2.view_get(&v, b"r1"), Some(Some(b"v1".to_vec())));

    let mut o3 = Overlay::new();
    o3.put_sorted_fresh(vec![(b"r2".to_vec(), b"v2".to_vec())]).unwrap();
    let v3 = o3.open_view();
    o3.clear();
    assert!(o3.sorted_runs().is_empty());
    assert_eq!(o3.view_get(&v3, b"r2"), Some(Some(b"v2".to_vec())));
}
