use super::*;
#[test]
fn splicing_a_leaf_equals_encoding_it() {
    let mut rng = Lcg(7);
    let mut node = LeafNode { entries: Vec::new() };
    let cap = node_capacity(PS);
    for round in 0..4000u64 {
        let payload = node.encode(PS).unwrap();
        let view = LeafView::parse(PageId(1), &payload).unwrap();
        let len = rng.below(4) as usize + 1;
        let key = rng.bytes(len);
        let value = if rng.below(8) == 0 {
            LeafValue::Overflow { first: PageId(round + 1), len: 9000 }
        } else {
            let len = rng.below(60) as usize;
            LeafValue::Inline(rng.bytes(len))
        };
        let full = node.entries.len() > 40;
        let (i, replace, add) = match view.search(&key) {
            Ok(i) => (i, true, (!full).then_some((key.as_slice(), &value))),
            Err(i) if full => (i.min(node.entries.len() - 1), true, None),
            Err(i) => (i, false, Some((key.as_slice(), &value))),
        };
        let spliced = leaf_splice(&payload, view.spans(), i, replace, add, cap).unwrap();
        if replace {
            node.entries.remove(i);
        }
        if let Some((k, v)) = add {
            node.entries.insert(i, entry(k, v.clone()));
        }
        assert_eq!(spliced, node.encode(PS).unwrap(), "round {round}");
    }
}

#[test]
fn leaf_apply_ops_raw_matches_owned_encode() {
    let mut rng = Lcg(0x10A_BEEF_9999);
    let max_inline = max_inline_value(PS);
    let cap = node_capacity(PS);
    let mut node = LeafNode {
        entries: (0..20u32)
            .map(|i| entry(&format!("k{:03}", i * 3).into_bytes(), LeafValue::Inline(vec![i as u8; 10])))
            .collect(),
    };
    // Include an untouched overflow value to prove raw copies preserve it.
    node.entries.push(entry(b"zzz_ovf", LeafValue::Overflow { first: PageId(42), len: 9000 }));
    let payload = node.encode(PS).unwrap();
    let spans = leaf_spans(PageId(1), &payload).unwrap();

    // No-op (absent delete + equal inline put).
    let same_val = [0u8; 10];
    let noop_ops: Vec<(&[u8], Option<&[u8]>)> = vec![(b"k000", Some(&same_val)), (b"k001", None)];
    assert_eq!(leaf_apply_ops_raw(&payload, &spans, &noop_ops, max_inline, 0, cap), Some(None));

    // Mixed inserts, updates, deletes (head, middle, tail).
    for round in 0..50u64 {
        let mut ops_owned: Vec<(Vec<u8>, Option<Vec<u8>>)> = vec![
            (b"a000".to_vec(), Some(rng.bytes(8))),
            (b"k000".to_vec(), None),
            (b"k003".to_vec(), Some(rng.bytes(16))),
            (b"k014".to_vec(), Some(rng.bytes(4))),
            (b"k021".to_vec(), None),
            (b"k057".to_vec(), Some(vec![round as u8; 20])),
            (b"m999".to_vec(), Some(b"tail".to_vec())),
        ];
        ops_owned.sort_by(|a, b| a.0.cmp(&b.0));
        let ops_ref: Vec<(&[u8], Option<&[u8]>)> =
            ops_owned.iter().map(|(k, v)| (k.as_slice(), v.as_deref())).collect();
        let got = leaf_apply_ops_raw(&payload, &spans, &ops_ref, max_inline, 0, cap)
            .expect("should take fast raw path")
            .expect("should modify leaf");

        let mut expected = node.clone();
        for (k, v) in &ops_owned {
            match (expected.search(k), v) {
                (Ok(i), Some(val)) => expected.entries[i].value = LeafValue::Inline(val.clone()),
                (Ok(i), None) => {
                    expected.entries.remove(i);
                }
                (Err(i), Some(val)) => {
                    expected.entries.insert(i, entry(k, LeafValue::Inline(val.clone())));
                }
                (Err(_), None) => {}
            }
        }
        assert_eq!(got, expected.encode(PS).unwrap(), "round {round}");
    }

    // Overflow touch falls back.
    let ovf_touch: Vec<(&[u8], Option<&[u8]>)> = vec![(b"zzz_ovf", None)];
    assert_eq!(leaf_apply_ops_raw(&payload, &spans, &ovf_touch, max_inline, 0, cap), None);
    // Underflow falls back when min_len is above resulting length.
    let del_ops: Vec<(&[u8], Option<&[u8]>)> = vec![(b"k000", None)];
    assert_eq!(leaf_apply_ops_raw(&payload, &spans, &del_ops, max_inline, cap, cap), None);
}

#[test]
fn size_rules_hold() {
    for ps in [4096u32, 8192, 16384, 32768, 65536] {
        let cap = node_capacity(ps);
        let max_leaf_cell = SLOT_LEN + LEAF_CELL_OVERHEAD + max_key_len(ps) + max_inline_value(ps);
        assert!(2 * max_leaf_cell + LEAF_HEADER_LEN <= cap, "ps {ps}");
        let max_int_cell = SLOT_LEN + INTERNAL_CELL_OVERHEAD + max_key_len(ps);
        assert!(3 * max_int_cell + INTERNAL_HEADER_LEN <= cap, "ps {ps}");
    }
    assert_eq!(max_key_len(8192), 1984);
}

const PS: u32 = 8192;

/// Small deterministic generator for the fuzz-style tests (no external RNG).
struct Lcg(u64);
impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

fn entry(key: &[u8], value: LeafValue) -> LeafEntry {
    LeafEntry { key: key.to_vec(), value }
}

#[test]
fn empty_leaf_roundtrip() {
    let node = LeafNode::default();
    let payload = node.encode(PS).unwrap();
    assert_eq!(payload, vec![0, 0, 0, 0]);
    assert_eq!(payload.len(), node.encoded_len());
    assert_eq!(LeafNode::decode(PageId(1), &payload).unwrap(), node);
}

#[test]
fn mixed_leaf_roundtrip_and_length() {
    let node = LeafNode {
        entries: vec![
            entry(b"a", LeafValue::Inline(vec![1, 2, 3])),
            entry(b"bb", LeafValue::Overflow { first: PageId(9), len: 100_000 }),
            entry(b"ccc", LeafValue::Inline(Vec::new())),
        ],
    };
    let payload = node.encode(PS).unwrap();
    // 4 + (2+7+1+3) + (2+7+2+8) + (2+7+3+0)
    assert_eq!(node.encoded_len(), 48);
    assert_eq!(payload.len(), 48);
    assert_eq!(LeafNode::decode(PageId(1), &payload).unwrap(), node);
    let spans = leaf_spans(PageId(1), &payload).unwrap();
    assert_eq!(spans.len(), 3);
    assert_eq!(span_key(&payload, &spans[1]), b"bb");
    assert_eq!(span_value(&payload, &spans[1]), LeafValueRef::Overflow { first: PageId(9), len: 100_000 });
    assert_eq!(span_value(&payload, &spans[2]), LeafValueRef::Inline(&[]));
}

#[test]
fn documented_leaf_example() {
    let payload: Vec<u8> = vec![1, 0, 0, 0, 6, 0, 1, 0, 0, 1, 0, 0, 0, b'k', b'v'];
    let spans = leaf_spans(PageId(1), &payload).unwrap();
    assert_eq!(
        spans,
        vec![LeafSpan { key_start: 13, key_len: 1, vtag: VTAG_INLINE, val_start: 14, vlen: 1 }]
    );
    let node = LeafNode::decode(PageId(1), &payload).unwrap();
    assert_eq!(node.entries, vec![entry(b"k", LeafValue::Inline(b"v".to_vec()))]);
    assert_eq!(node.encode(PS).unwrap(), payload);
}

#[test]
fn max_size_leaf_cells_fit_two_per_node() {
    let k1 = vec![0u8; max_key_len(PS)];
    let k2 = vec![1u8; max_key_len(PS)];
    let node = LeafNode {
        entries: vec![
            entry(&k1, LeafValue::Inline(vec![7u8; max_inline_value(PS)])),
            entry(&k2, LeafValue::Inline(vec![8u8; max_inline_value(PS)])),
        ],
    };
    let payload = node.encode(PS).unwrap();
    assert_eq!(payload.len(), node.encoded_len());
    assert_eq!(LeafNode::decode(PageId(3), &payload).unwrap(), node);
}

#[test]
fn leaf_overflow_is_internal_error() {
    let k = |b: u8| vec![b; max_key_len(PS)];
    let node = LeafNode {
        entries: vec![
            entry(&k(0), LeafValue::Inline(vec![0u8; max_inline_value(PS)])),
            entry(&k(1), LeafValue::Inline(vec![0u8; max_inline_value(PS)])),
            entry(&k(2), LeafValue::Inline(vec![0u8; max_inline_value(PS)])),
        ],
    };
    let err = node.encode(PS).unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::INTERNAL_ERROR);
    assert!(err.message.starts_with("leaf node overflow: "), "{}", err.message);
}

#[test]
fn leaf_encode_rejects_unordered_keys() {
    let node = LeafNode {
        entries: vec![entry(b"b", LeafValue::Inline(vec![])), entry(b"a", LeafValue::Inline(vec![]))],
    };
    assert!(node.encode(PS).is_err());
    let dup = LeafNode {
        entries: vec![entry(b"a", LeafValue::Inline(vec![])), entry(b"a", LeafValue::Inline(vec![]))],
    };
    assert!(dup.encode(PS).is_err());
}

#[test]
fn leaf_encode_rejects_null_overflow_page() {
    let node = LeafNode { entries: vec![entry(b"a", LeafValue::Overflow { first: PageId::NONE, len: 9 })] };
    assert!(node.encode(PS).is_err());
}

#[test]
fn leaf_parse_reports_reasons() {
    let e = leaf_spans(PageId(1), &[]).unwrap_err();
    assert_eq!(e.sqlstate, pgarbor_common::SqlState::DATA_CORRUPTED);
    assert_eq!(e.detail.as_deref(), Some("truncated leaf header"));

    let e = leaf_spans(PageId(1), &[0, 0, 1, 0]).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("leaf with level 1"));

    // one slot pointing into the header
    let e = leaf_spans(PageId(1), &[1, 0, 0, 0, 2, 0]).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("cell 0 out of bounds"));

    // unknown value tag 7
    let e = leaf_spans(PageId(1), &[1, 0, 0, 0, 6, 0, 1, 0, 7, 0, 0, 0, 0, b'k']).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("cell 0 has unknown value tag 7"));

    // overflow cell with a zero first page
    let mut p = vec![1, 0, 0, 0, 6, 0, 1, 0, 1, 1, 0, 0, 0, b'k'];
    p.extend_from_slice(&[0u8; 8]);
    let e = leaf_spans(PageId(1), &p).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("cell 0 has null overflow pointer"));

    // keys out of order: "b" then "a"
    let p = vec![
        2, 0, 0, 0, // nkeys 2, level 0
        8, 0, 16, 0, // slots
        1, 0, 0, 0, 0, 0, 0, b'b', // cell 0: key "b", inline empty value
        1, 0, 0, 0, 0, 0, 0, b'a', // cell 1: key "a", inline empty value
    ];
    let e = leaf_spans(PageId(1), &p).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("keys out of order at cell 1"));
}

fn sample_internal() -> InternalNode {
    InternalNode {
        level: 1,
        first_child: PageId(2),
        entries: vec![
            InternalEntry { key: b"m".to_vec(), child: PageId(3) },
            InternalEntry { key: b"t".to_vec(), child: PageId(4) },
        ],
    }
}

#[test]
fn internal_roundtrip() {
    let node = sample_internal();
    let payload = node.encode(PS).unwrap();
    // 12 + 2 * (2 + 10 + 1)
    assert_eq!(payload.len(), 38);
    assert_eq!(payload.len(), node.encoded_len());
    assert_eq!(InternalNode::decode(PageId(5), &payload).unwrap(), node);
    let (level, first, spans) = internal_spans(PageId(5), &payload).unwrap();
    assert_eq!((level, first, spans.len()), (1, PageId(2), 2));
    assert_eq!(internal_span_key(&payload, &spans[1]), b"t");
    assert_eq!(spans[1].child, PageId(4));
}

#[test]
fn internal_single_separator_roundtrip() {
    let node = InternalNode {
        level: 3,
        first_child: PageId(1),
        entries: vec![InternalEntry { key: Vec::new(), child: PageId(2) }],
    };
    let payload = node.encode(PS).unwrap();
    assert_eq!(payload.len(), node.encoded_len());
    assert_eq!(InternalNode::decode(PageId(1), &payload).unwrap(), node);
}

#[test]
fn internal_encode_rejects_invalid_input() {
    let mut n = sample_internal();
    n.entries.clear();
    assert!(n.encode(PS).is_err());

    let mut n = sample_internal();
    n.level = 0;
    assert!(n.encode(PS).is_err());

    let mut n = sample_internal();
    n.first_child = PageId::NONE;
    assert!(n.encode(PS).is_err());

    let mut n = sample_internal();
    n.entries[1].child = PageId::NONE;
    assert!(n.encode(PS).is_err());

    let mut n = sample_internal();
    n.entries[1].key = b"a".to_vec();
    assert!(n.encode(PS).is_err());
}

#[test]
fn internal_parse_reports_reasons() {
    let e = internal_spans(PageId(1), &[1, 0, 0, 0]).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("truncated internal header"));
    let mut p = sample_internal().encode(PS).unwrap();
    p[2] = 0; // level 0
    let e = internal_spans(PageId(1), &p).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("internal node with level 0"));
    let mut p = sample_internal().encode(PS).unwrap();
    p[0] = 0;
    p[1] = 0;
    let e = internal_spans(PageId(1), &p).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("internal node without separators"));
    let mut p = sample_internal().encode(PS).unwrap();
    p[4..12].copy_from_slice(&[0u8; 8]);
    let e = internal_spans(PageId(1), &p).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("null child pointer at 0"));
    let mut p = sample_internal().encode(PS).unwrap();
    // second cell's child becomes null: cell 1 carries child index 2
    let off = u16::from_le_bytes([p[14], p[15]]) as usize;
    p[off + 2..off + 10].copy_from_slice(&[0u8; 8]);
    let e = internal_spans(PageId(1), &p).unwrap_err();
    assert_eq!(e.detail.as_deref(), Some("null child pointer at 2"));
}

#[test]
fn random_payloads_never_panic() {
    let mut rng = Lcg(0x5EED_1234_ABCD_0001);
    for _ in 0..20_000 {
        let len = rng.below(300) as usize;
        let mut p = rng.bytes(len);
        // Bias the header so the slot/cell paths are exercised, not just the truncation check.
        if len >= 12 && rng.below(2) == 0 {
            p[0] = rng.below(8) as u8;
            p[1] = 0;
            p[2] = rng.below(3) as u8;
            p[3] = 0;
        }
        let _ = leaf_spans(PageId(1), &p);
        let _ = internal_spans(PageId(1), &p);
        let _ = LeafNode::decode(PageId(1), &p);
        let _ = InternalNode::decode(PageId(1), &p);
    }
}

#[test]
fn mutated_valid_payloads_never_panic() {
    let mut rng = Lcg(0xFEED_BEEF_0042_0007);
    let leaf = LeafNode {
        entries: vec![
            entry(b"alpha", LeafValue::Inline(vec![1, 2, 3, 4])),
            entry(b"beta", LeafValue::Overflow { first: PageId(5), len: 70_000 }),
            entry(b"gamma", LeafValue::Inline(vec![9; 20])),
        ],
    }
    .encode(PS)
    .unwrap();
    let internal = sample_internal().encode(PS).unwrap();
    for base in [&leaf, &internal] {
        for _ in 0..10_000 {
            let mut p = base.clone();
            let flips = 1 + rng.below(4) as usize;
            for _ in 0..flips {
                let at = rng.below(p.len() as u64) as usize;
                p[at] = rng.next_u64() as u8;
            }
            let cut = rng.below(p.len() as u64 + 1) as usize;
            p.truncate(cut);
            let _ = leaf_spans(PageId(1), &p);
            let _ = internal_spans(PageId(1), &p);
            let _ = leaf_get_direct(PageId(1), &p, b"beta");
            let _ = internal_child_direct(PageId(1), &p, b"m");
        }
    }
}

#[test]
fn leaf_get_direct_and_internal_child_direct_match_spans() {
    let mut leaf = LeafNode::default();
    for i in 0..80u32 {
        let k = format!("key-{i:03}").into_bytes();
        let v = if i == 42 {
            LeafValue::Overflow { first: PageId(99), len: 12_345 }
        } else {
            LeafValue::Inline(format!("val-{i:03}").into_bytes())
        };
        leaf.entries.push(entry(&k, v));
    }
    let lp = leaf.encode(PS).unwrap();
    for i in 0..80u32 {
        let k = format!("key-{i:03}").into_bytes();
        let got = leaf_get_direct(PageId(10), &lp, &k).unwrap();
        if i == 42 {
            assert_eq!(got, Some(LeafValueRef::Overflow { first: PageId(99), len: 12_345 }));
        } else {
            let ev = format!("val-{i:03}").into_bytes();
            assert_eq!(got, Some(LeafValueRef::Inline(ev.as_slice())));
        }
    }
    for miss in [&b""[..], b"key-", b"key-000a", b"key-079a", b"zzz"] {
        assert_eq!(leaf_get_direct(PageId(10), &lp, miss).unwrap(), None);
    }

    // Empty leaf accepted (matches leaf_spans).
    let empty = LeafNode::default().encode(PS).unwrap();
    assert_eq!(leaf_get_direct(PageId(10), &empty, b"a").unwrap(), None);

    // Corruption checks on header and probed cells.
    assert_eq!(
        leaf_get_direct(PageId(10), &[], b"a").unwrap_err().detail.as_deref(),
        Some("truncated leaf header")
    );
    assert_eq!(
        leaf_get_direct(PageId(10), &[0, 0, 2, 0], b"a").unwrap_err().detail.as_deref(),
        Some("leaf with level 2")
    );
    assert_eq!(
        leaf_get_direct(PageId(10), &[1, 0, 0, 0, 2, 0], b"a").unwrap_err().detail.as_deref(),
        Some("cell 0 out of bounds")
    );
    let mut null_ovf = vec![1, 0, 0, 0, 6, 0, 1, 0, 1, 1, 0, 0, 0, b'k'];
    null_ovf.extend_from_slice(&[0u8; 8]);
    assert_eq!(
        leaf_get_direct(PageId(10), &null_ovf, b"k").unwrap_err().detail.as_deref(),
        Some("cell 0 has null overflow pointer")
    );
    let bad_tag = vec![1, 0, 0, 0, 6, 0, 1, 0, 9, 0, 0, 0, 0, b'k'];
    assert_eq!(
        leaf_get_direct(PageId(10), &bad_tag, b"k").unwrap_err().detail.as_deref(),
        Some("cell 0 has unknown value tag 9")
    );
    // Probed ordering inversion across 3 cells: ["c", "b", "a"], searching "d".
    let ooo = vec![
        3, 0, 0, 0,
        10, 0, 18, 0, 26, 0,
        1, 0, 0, 0, 0, 0, 0, b'c',
        1, 0, 0, 0, 0, 0, 0, b'b',
        1, 0, 0, 0, 0, 0, 0, b'a',
    ];
    let err = leaf_get_direct(PageId(10), &ooo, b"d").unwrap_err();
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::DATA_CORRUPTED);
    assert_eq!(err.detail.as_deref(), Some("keys out of order at cell 2"));

    // Internal routing & patch_internal_child_at.
    let mut internal = InternalNode { level: 2, first_child: PageId(100), entries: Vec::new() };
    for i in 0..40u32 {
        internal.entries.push(InternalEntry {
            key: format!("s{:03}", i * 2 + 1).into_bytes(),
            child: PageId(101 + i as u64),
        });
    }
    let ip = internal.encode(PS).unwrap();
    let (_, _, spans) = internal_spans(PageId(20), &ip).unwrap();
    for i in 0..=81u32 {
        let k = format!("s{i:03}").into_bytes();
        let (lvl, route) = internal_child_direct(PageId(20), &ip, &k).unwrap();
        assert_eq!(lvl, 2);
        let want_idx = internal.child_index(&k);
        assert_eq!(route.child_idx, want_idx);
        assert_eq!(route.child, internal.child_at(want_idx));
        let patched_direct = patch_internal_child_at(&ip, route.child_off, PageId(9000 + i as u64));
        let patched_span = patch_internal_child(&ip, &spans, want_idx, PageId(9000 + i as u64));
        assert_eq!(patched_direct, patched_span);
        let (_, after) = internal_child_direct(PageId(20), &patched_direct, &k).unwrap();
        assert_eq!(after.child, PageId(9000 + i as u64));
    }

    // Internal header and probed-cell errors.
    assert_eq!(
        internal_child_direct(PageId(20), &[1, 0], b"a").unwrap_err().detail.as_deref(),
        Some("truncated internal header")
    );
    let mut bad_int = ip.clone();
    bad_int[2] = 0;
    assert_eq!(
        internal_child_direct(PageId(20), &bad_int, b"s000").unwrap_err().detail.as_deref(),
        Some("internal node with level 0")
    );
    let mut null_c0 = ip.clone();
    null_c0[4..12].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        internal_child_direct(PageId(20), &null_c0, b"s000").unwrap_err().detail.as_deref(),
        Some("null child pointer at 0")
    );
    // Probe cell mid = 20 (child index 21) with null child pointer.
    let mut null_cmid = ip.clone();
    let off = u16::from_le_bytes([null_cmid[12 + 20 * 2], null_cmid[13 + 20 * 2]]) as usize;
    null_cmid[off + 2..off + 10].copy_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        internal_child_direct(PageId(20), &null_cmid, b"s041").unwrap_err().detail.as_deref(),
        Some("null child pointer at 21")
    );
}

#[test]
fn leaf_replace_same_size_inline_and_leaf_splice_match_encode() {
    let cap = node_capacity(PS);
    let max_inline = max_inline_value(PS);
    let mut node = LeafNode {
        entries: (0..25u32)
            .map(|i| entry(&format!("k{i:03}").into_bytes(), LeafValue::Inline(format!("v{i:03}-aaaa").into_bytes())))
            .collect(),
    };
    node.entries.push(entry(b"ovf", LeafValue::Overflow { first: PageId(7), len: 5000 }));
    let payload = node.encode(PS).unwrap();

    // Single-op no-op.
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", Some(b"v005-aaaa"))], max_inline, 0, cap)
            .unwrap(),
        LeafInPlaceOutcome::Unchanged
    );
    // Single-op same-size replace.
    let LeafInPlaceOutcome::Replaced(got) = leaf_replace_same_size_inline(
        PageId(1),
        &payload,
        &[(b"k005", Some(b"v005-ZZZZ"))],
        max_inline,
        0,
        cap,
    )
    .unwrap() else {
        panic!("expected Replaced");
    };
    let mut expected = node.clone();
    expected.entries[5].value = LeafValue::Inline(b"v005-ZZZZ".to_vec());
    assert_eq!(got, expected.encode(PS).unwrap());

    // Multi-op same-size replace (including one unchanged op).
    let ops: Vec<(&[u8], Option<&[u8]>)> = vec![
        (b"k000", Some(b"v000-1111")),
        (b"k005", Some(b"v005-aaaa")), // unchanged
        (b"k012", Some(b"v012-2222")),
        (b"k024", Some(b"v024-3333")),
    ];
    let LeafInPlaceOutcome::Replaced(got_multi) =
        leaf_replace_same_size_inline(PageId(1), &payload, &ops, max_inline, 0, cap).unwrap()
    else {
        panic!("expected Replaced for multi-op");
    };
    let mut expected_multi = node.clone();
    expected_multi.entries[0].value = LeafValue::Inline(b"v000-1111".to_vec());
    expected_multi.entries[12].value = LeafValue::Inline(b"v012-2222".to_vec());
    expected_multi.entries[24].value = LeafValue::Inline(b"v024-3333".to_vec());
    assert_eq!(got_multi, expected_multi.encode(PS).unwrap());

    // Fallbacks: insert, delete, length change, overflow, underflow, >16 ops.
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k999", Some(b"v999-aaaa"))], max_inline, 0, cap)
            .unwrap(),
        LeafInPlaceOutcome::Fallback
    );
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", None)], max_inline, 0, cap).unwrap(),
        LeafInPlaceOutcome::Fallback
    );
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", Some(b"short"))], max_inline, 0, cap)
            .unwrap(),
        LeafInPlaceOutcome::Fallback
    );
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &[(b"ovf", Some(b"12345678"))], max_inline, 0, cap)
            .unwrap(),
        LeafInPlaceOutcome::Fallback
    );
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &[(b"k005", Some(b"v005-ZZZZ"))], max_inline, cap, cap)
            .unwrap(),
        LeafInPlaceOutcome::Fallback
    );
    // Non-ascending ops fall back.
    assert_eq!(
        leaf_replace_same_size_inline(
            PageId(1),
            &payload,
            &[(b"k006", Some(b"v006-XXXX")), (b"k005", Some(b"v005-XXXX"))],
            max_inline,
            0,
            cap,
        )
        .unwrap(),
        LeafInPlaceOutcome::Fallback
    );
    // > MAX_INPLACE_LEAF_OPS falls back.
    let many: Vec<(Vec<u8>, Vec<u8>)> = (0..17u32)
        .map(|i| (format!("k{i:03}").into_bytes(), format!("v{i:03}-XXXX").into_bytes()))
        .collect();
    let many_ops: Vec<(&[u8], Option<&[u8]>)> = many.iter().map(|(k, v)| (k.as_slice(), Some(v.as_slice()))).collect();
    assert_eq!(
        leaf_replace_same_size_inline(PageId(1), &payload, &many_ops, max_inline, 0, cap).unwrap(),
        LeafInPlaceOutcome::Fallback
    );

    // `leaf_splice` same-size inline fast path matches full encode.
    let spans = leaf_spans(PageId(1), &payload).unwrap();
    let spliced = leaf_splice(&payload, &spans, 5, true, Some((b"k005", &LeafValue::Inline(b"v005-ZZZZ".to_vec()))), cap).unwrap();
    assert_eq!(spliced, expected.encode(PS).unwrap());
}
