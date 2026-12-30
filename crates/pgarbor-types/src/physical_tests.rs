use super::*;
use crate::context::{IoConfig, IoCtx};
use crate::io;
use crate::registry::builtin_env;

fn size(ty: Oid, text: &str) -> usize {
    let cfg = IoConfig::default();
    let d = io::input(&IoCtx::new(builtin_env(), &cfg), TypeId::of(ty), text).expect(text);
    stored_size(builtin_env(), ty, &d).expect(text)
}

/// `pg_column_size` of stored columns on PostgreSQL 18.6.
#[test]
fn stored_sizes_match_postgres() {
    for (text, want) in [("0", 3), ("1.5", 7), ("123456789.123", 11), ("1e100", 5), ("1e-73", 7), ("NaN", 3)] {
        assert_eq!(size(1700, text), want, "numeric {text}");
    }
    assert_eq!(size(25, ""), 1);
    assert_eq!(size(25, &"x".repeat(126)), 127);
    assert_eq!(size(25, &"x".repeat(127)), 131);
    for (text, want) in [("{}", 13), ("{1,2,3}", 33), ("{1,NULL,3}", 37), ("[5:6]={1,2}", 29)] {
        assert_eq!(size(1007, text), want, "int4[] {text}");
    }
    for (text, want) in [("{a,bcd}", 37), ("{{a,b},{c,d}}", 61), ("{NULL}", 29)] {
        assert_eq!(size(1009, text), want, "text[] {text}");
    }
    for (text, want) in [
        ("{}", 5),
        (r#"{"a":1,"b":"xy"}"#, 35),
        ("[1,2.5,[true,null]]", 49),
        (r#""str""#, 12),
        (r#"{"a":{"b":[1,2,{"c":1.25}]},"long":"value"}"#, 108),
        ("123", 17),
    ] {
        assert_eq!(size(3802, text), want, "jsonb {text}");
    }
    assert_eq!(size(1562, "101010101010"), 7);
    assert_eq!(size(16, "t"), 1);
    assert_eq!(size(1186, "1 day"), 16);
    // path and polygon.
    assert_eq!(size(602, "[(0,0),(1,1)]"), 45);
    assert_eq!(size(604, "((0,0),(1,1),(2,0))"), 85);
    // int4range, numrange, int8range.
    for (ty, text, want) in [
        (3904, "[1,5)", 14), (3904, "empty", 6), (3904, "(,3)", 10),
        (3906, "[1.5,2.25]", 20), (3906, "(1,]", 11), (3926, "(,5)", 14),
    ] {
        assert_eq!(size(ty, text), want, "range {text}");
    }
    // int4multirange, nummultirange, int8multirange.
    for (ty, text, want) in [
        (4451, "{[1,5),[7,9)}", 33), (4451, "{}", 9), (4532, "{[1,2],[3.5,4]}", 41),
        (4536, "{}", 13), (4536, "{[1,2),[4,6),[8,9)}", 69),
    ] {
        assert_eq!(size(ty, text), want, "multirange {text}");
    }
    assert_eq!(size(869, "1.2.3.4"), 7);
    assert_eq!(size(869, "::1"), 19);
}

fn incompressible_text(len: usize) -> String {
    let mut seed = 0x12345678u32;
    (0..len).map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        char::from(33 + (seed % 94) as u8)
    }).collect()
}

#[test]
fn equal_toast_candidates_keep_attribute_order() {
    let env = builtin_env();
    let text = Datum::text(incompressible_text(1097));
    let types = [TypeId::TEXT, TypeId::BOOL, TypeId::TEXT];
    assert_eq!(tuple_size(env, &types, &[text.clone(), Datum::Bool(true), text]).expect("tuple"), 1145);
}

#[test]
fn main_storage_is_compressed_and_stays_inline() {
    let env = builtin_env();
    let cfg = IoConfig::default();
    let ty = TypeId::of(1700);
    let numeric = io::input(&IoCtx::new(env, &cfg), ty, &"12345679".repeat(750)).expect("numeric");
    let inline = stored_size(env, ty.oid, &numeric).expect("size");
    assert!(inline > TOAST_THRESHOLD);
    assert!(inline < TOAST_TARGET_MAIN);
    // PostgreSQL 18.6: `pg_column_size` of the stored value is 52, of its row 76.
    assert_eq!(tuple_size(env, &[ty], std::slice::from_ref(&numeric)).expect("tuple"), 76);
    // A long text beside it moves out of line and leaves a pointer.
    let text = Datum::Text(incompressible_text(5000));
    assert_eq!(tuple_size(env, &[ty, TypeId::TEXT], &[numeric, text]).expect("tuple"), 76 + TOAST_POINTER);
}

/// PostgreSQL 18.6 `lp_len`: a value too wide on its own leaves the row before another is tried.
#[test]
fn a_value_moved_out_of_line_spares_narrower_ones_from_compression() {
    let row = [Datum::Text(incompressible_text(5000)), Datum::Text("x".repeat(1000))];
    assert_eq!(tuple_size(builtin_env(), &[TypeId::TEXT, TypeId::TEXT], &row).expect("size"), 1048);
}

#[test]
fn rows_fill_pages_like_postgres() {
    let env = builtin_env();
    let types = [TypeId::INT4, TypeId::INT4];
    let two_ints = tuple_size(env, &types, &[Datum::Int4(1), Datum::Int4(2)]).expect("size");
    assert_eq!(two_ints, 32);
    let mut heap = HeapLayout::new(100);
    let positions: Vec<_> = (0..100_000).map(|_| heap.place(two_ints)).collect();
    assert_eq!(positions[225], (0, 226));
    assert_eq!(positions[226], (1, 1));
    // PostgreSQL 18.6: relpages = 443.
    assert_eq!(heap.pages(), 443);
    // A NULL adds the bitmap; bigint after int is aligned.
    assert_eq!(tuple_size(env, &types, &[Datum::Null, Datum::Int4(2)]).expect("size"), 28);
    assert_eq!(tuple_size(env, &[TypeId::INT4, TypeId::INT8], &[Datum::Int4(1), Datum::Int8(2)]).expect("size"), 40);
    // Pinned PostgreSQL: repeat('x', 5000) compresses to 69 bytes and stays inline.
    let long = [Datum::Int4(1), Datum::Text("x".repeat(5000))];
    assert_eq!(tuple_size(env, &[TypeId::INT4, TypeId::TEXT], &long).expect("size"), 97);
    let incompressible = [Datum::Int4(1), Datum::Text(incompressible_text(5000))];
    assert_eq!(tuple_size(env, &[TypeId::INT4, TypeId::TEXT], &incompressible).expect("size"), 24 + 4 + 18);
    assert_eq!(btree_pages(0, 8), 1);
    assert_eq!(btree_pages(50, 8), 2);
}

/// PostgreSQL 18.7 `pg_column_size` of anonymous `ROW(...)` records (`TYP-60`).
#[test]
fn anonymous_record_sizes_match_postgres() {
    let env = builtin_env();
    let rec = |fields: Vec<Datum>| Datum::Record(fields.into());
    assert_eq!(value_size(env, oids::RECORD, &rec(vec![Datum::Int4(1), Datum::text("abc")])).expect("row(1,'abc')"), 32);
    assert_eq!(value_size(env, oids::RECORD, &rec(vec![Datum::Int4(1), Datum::text("a")])).expect("row(1,'a')"), 30);
    assert_eq!(value_size(env, oids::RECORD, &rec(vec![Datum::Null, Datum::Null])).expect("row(null,null)"), 24);
    assert_eq!(value_size(env, oids::RECORD, &rec(vec![])).expect("row()"), 24);
    // Nested anonymous record: inner ROW(2, 'a') is 30 bytes (27 packed inside outer tuple).
    let nested = rec(vec![Datum::Int4(1), rec(vec![Datum::Int4(2), Datum::text("a")])]);
    assert_eq!(value_size(env, oids::RECORD, &nested).expect("nested row"), 55);
    assert_eq!(stored_size(env, oids::RECORD, &nested).expect("nested stored"), 52);
    // With a registered anon_record descriptor (including UNKNOWN fallback and nested shape).
    let inner_ty = crate::anon_record::record_type(env, [TypeId::INT4, TypeId::TEXT]).expect("inner shape");
    let outer_ty = crate::anon_record::record_type(env, [TypeId::INT4, inner_ty]).expect("outer shape");
    assert_eq!(tuple_size(env, &[outer_ty], &[nested]).expect("tuple with anon shape"), 24 + 52);
    let unk_ty = crate::anon_record::record_type(env, [TypeId::INT4, TypeId::of(oids::UNKNOWN)]).expect("unknown shape");
    assert_eq!(
        tuple_size(env, &[unk_ty], &[rec(vec![Datum::Int4(1), Datum::text("abc")])]).expect("tuple with unknown"),
        24 + 29,
    );
    // Unregistered anonymous records covering arrays, tsquery, geo, timetz, macaddr/macaddr8, and 126/127-byte text.
    let cfg = IoConfig::default();
    let parse = |ty: Oid, text: &str| io::input(&IoCtx::new(env, &cfg), TypeId::of(ty), text).expect(text);
    for (label, datum, want) in [
        ("int4[]", parse(oids::INT4_ARRAY, "{1,2,3}"), 57),
        ("tsquery", parse(oids::TSQUERY, "a"), 46),
        ("point", parse(oids::POINT, "(1,2)"), 40),
        ("timetz", parse(oids::TIMETZ, "01:02:03+00"), 36),
        ("macaddr", parse(oids::MACADDR, "08:00:2b:01:02:03"), 30),
        ("macaddr8", parse(oids::MACADDR8, "08:00:2b:01:02:03:04:05"), 32),
        ("text126", Datum::text("a".repeat(126)), 151),
        ("text127", Datum::text("a".repeat(127)), 155),
    ] {
        assert_eq!(value_size(env, oids::RECORD, &rec(vec![datum])).expect(label), want, "{label}");
    }
}
