use super::*;
use crate::catalog_data::{ImplModule, PROCS};
use crate::context::IoConfig;
use crate::registry;

fn code_and_message<T: std::fmt::Debug>(r: Result<T>) -> (String, String) {
    let e = r.expect_err("expected an error").into_inner();
    (e.sqlstate.code().to_string(), e.message)
}

#[test]
fn oid_parse_base0_and_sign_wrap() {
    assert_eq!(parse_oid("-1", "oid").expect("wrap"), 4_294_967_295);
    assert_eq!(parse_oid("-2147483648", "oid").expect("min"), 2_147_483_648);
    assert_eq!(parse_oid("010", "oid").expect("octal"), 8);
    assert_eq!(parse_oid("0x1F", "oid").expect("hex"), 31);
    assert_eq!(parse_oid("  42  ", "oid").expect("whitespace"), 42);
    assert!(parse_oid("08", "oid").is_err());
    assert!(parse_oid("-2147483649", "oid").is_err());
}

#[test]
fn oid_parse_errors_match_pg() {
    let (code, msg) = code_and_message(parse_oid("4294967296", "oid"));
    assert_eq!(code, "22003");
    assert_eq!(msg, "value \"4294967296\" is out of range for type oid");
    let (code, msg) = code_and_message(parse_oid("x", "oid"));
    assert_eq!(code, "22P02");
    assert_eq!(msg, "invalid input syntax for type oid: \"x\"");
}

#[test]
fn xid8_is_unsigned_64_bit() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let ty = TypeId::of(oids::XID8);
    let d = input(&ctx, ty, "-1").expect("xid8");
    assert_eq!(d, Datum::Int8(-1));
    assert_eq!(output(&ctx, ty, &d).expect("out"), "18446744073709551615");
}

#[test]
fn int2vector_and_oidvector_text() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let v = input(&ctx, TypeId::of(oids::INT2VECTOR), "1 2").expect("int2vector");
    assert_eq!(output(&ctx, TypeId::of(oids::INT2VECTOR), &v).expect("out"), "1 2");
    let (code, _) = code_and_message(input(&ctx, TypeId::of(oids::INT2VECTOR), "1\t2"));
    assert_eq!(code, "22P02");
    let (code, msg) = code_and_message(input(&ctx, TypeId::of(oids::INT2VECTOR), "99999"));
    assert_eq!(code, "22003");
    assert_eq!(msg, "value \"99999\" is out of range for type smallint");
    let o = input(&ctx, TypeId::of(oids::OIDVECTOR), "").expect("empty oidvector");
    assert_eq!(output(&ctx, TypeId::of(oids::OIDVECTOR), &o).expect("out"), "");
}

#[test]
fn pg_lsn_roundtrip() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let ty = TypeId::of(oids::PG_LSN);
    let d = input(&ctx, ty, "0/16B6C50").expect("lsn");
    assert_eq!(output(&ctx, ty, &d).expect("out"), "0/16B6C50");
    let (code, msg) = code_and_message(input(&ctx, ty, "x"));
    assert_eq!(code, "22P02");
    assert_eq!(msg, "invalid input syntax for type pg_lsn: \"x\"");
}

#[test]
fn reg_input_and_output_without_catalog() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    let ty = TypeId::of(oids::REGCLASS);
    assert_eq!(output(&ctx, ty, &Datum::Oid(0)).expect("dash"), "-");
    let (code, msg) = code_and_message(input(&ctx, ty, "nosuch"));
    assert_eq!(code, "42P01");
    assert_eq!(msg, "relation \"nosuch\" does not exist");
    let (code, _) = code_and_message(input(&ctx, TypeId::of(oids::REGNAMESPACE), "nosuch"));
    assert_eq!(code, "3F000");
}

#[test]
fn regtype_output_uses_format_type() {
    let cfg = IoConfig::default();
    let ctx = IoCtx::new(registry::builtin_env(), &cfg);
    assert_eq!(output(&ctx, TypeId::of(oids::REGTYPE), &Datum::Oid(23)).expect("regtype"), "integer");
}

#[test]
fn extended_hashes_agree_with_plain_hashes_under_zero_seed() {
    for k in [0u32, 1, 12_345, u32::MAX] {
        assert_eq!(hash_uint32_ext(k, 0) as u32, hash_uint32(k));
        assert_eq!(hash_bytes(&k.to_le_bytes()), hash_uint32(k));
    }
    let bytes = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];
    assert_eq!(hash_bytes_ext(&bytes, 0) as u32, hash_bytes(&bytes));
}

#[test]
fn oidvector_compare_is_length_first() {
    let a = Array { elem: oids::OID, dims: vec![(2, 0)], items: vec![Datum::Oid(1), Datum::Oid(2)] };
    let b = Array { elem: oids::OID, dims: vec![(1, 0)], items: vec![Datum::Oid(9)] };
    assert_eq!(vector_cmp(&a, &b).expect("len"), 1);
    assert_eq!(vector_cmp(&b, &a).expect("len"), -1);
    let c = Array { elem: oids::OID, dims: vec![(2, 0)], items: vec![Datum::Oid(1), Datum::Oid(3)] };
    assert_eq!(vector_cmp(&a, &c).expect("elem"), -1);
}

#[test]
fn every_oidtypes_proc_has_an_implementation() {
    for p in PROCS.iter().filter(|p| p.module == ImplModule::OidTypes) {
        assert!(lookup(p).is_some(), "no implementation for {} ({})", p.name, p.prosrc);
    }
}
