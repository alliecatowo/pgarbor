//! PG 18.7 oracle-verified tests for built-in `hash_record(_extended)` and `hash_array(_extended)`.
use super::*;
use crate::anon_record;
use crate::array::Array;
use crate::context::{CompositeField, IoConfig, IoCtx, RegKind, TestSession, TypeEnv};
use crate::datum::{Datum, TypeId};
use crate::geometry::{Geo, Point};
use crate::io;
use crate::oids;
use crate::registry::{builtin_env, TypeInfo};
use crate::text::collate::{TextCollation, TextOrder};
use crate::text::encoding;
use crate::text::locale::{Ctype, DatabaseText};
use pgarbor_common::{Oid, SqlState};
use std::sync::Arc;

const COMP_H: Oid = 900_101;
const COMP_H_ARR: Oid = 900_102;
const COMP_J: Oid = 900_103;
const COMP_J_ARR: Oid = 900_104;
const DOM_JSON: Oid = 900_105;
const DOM_INTERVAL: Oid = 900_106;
const ROLE_POSTGRES: Oid = 10;

struct HashTestEnv {
    encoding: i32,
    collation: Option<Arc<TextCollation>>,
}

impl Default for HashTestEnv {
    fn default() -> Self {
        Self { encoding: encoding::UTF8, collation: None }
    }
}

struct TypeStub {
    typtype: u8,
    category: u8,
    relid: Oid,
    elem: Oid,
    array: Oid,
    basetype: Oid,
}

fn type_info_stub(oid: Oid, name: &'static str, stub: TypeStub) -> TypeInfo {
    let TypeStub { typtype, category, relid, elem, array, basetype } = stub;
    let (input, output, receive, send) = match typtype {
        b'c' => ("record_in", "record_out", "record_recv", "record_send"),
        b'd' => ("domain_in", "textout", "domain_recv", "textsend"),
        _ => ("array_in", "array_out", "array_recv", "array_send"),
    };
    TypeInfo {
        oid, name: name.into(), namespace: 2200, len: -1, byval: false, typtype, category, preferred: false,
        delim: b',', relid, elem, array, input, output, receive, send, align: b'd', storage: b'x',
        basetype, typmod: -1, ndims: 0, collation: 0,
    }
}

impl TypeEnv for HashTestEnv {
    fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
        match oid {
            COMP_H => Some(type_info_stub(COMP_H, "comp_h", TypeStub { typtype: b'c', category: b'C', relid: COMP_H, elem: 0, array: COMP_H_ARR, basetype: 0 })),
            COMP_H_ARR => Some(type_info_stub(COMP_H_ARR, "_comp_h", TypeStub { typtype: b'b', category: b'A', relid: 0, elem: COMP_H, array: 0, basetype: 0 })),
            COMP_J => Some(type_info_stub(COMP_J, "comp_j", TypeStub { typtype: b'c', category: b'C', relid: COMP_J, elem: 0, array: COMP_J_ARR, basetype: 0 })),
            COMP_J_ARR => Some(type_info_stub(COMP_J_ARR, "_comp_j", TypeStub { typtype: b'b', category: b'A', relid: 0, elem: COMP_J, array: 0, basetype: 0 })),
            DOM_JSON => Some(type_info_stub(DOM_JSON, "dj", TypeStub { typtype: b'd', category: b'U', relid: 0, elem: 0, array: 0, basetype: oids::JSON })),
            DOM_INTERVAL => Some(type_info_stub(DOM_INTERVAL, "di", TypeStub { typtype: b'd', category: b'U', relid: 0, elem: 0, array: 0, basetype: oids::INTERVAL })),
            _ => builtin_env().type_info(oid),
        }
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        builtin_env().type_by_name(schema, typname)
    }
    fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> {
        let cf = |n: &str, t: TypeId| CompositeField { name: n.into(), type_id: t, dropped: false, collation: 0 };
        match type_oid {
            COMP_H => Some(Arc::from(vec![cf("a", TypeId::INT4), cf("b", TypeId::TEXT)])),
            COMP_J => Some(Arc::from(vec![cf("k", TypeId::INT4), cf("j", TypeId::JSONB)])),
            _ => None,
        }
    }
    fn knows_roles(&self) -> bool {
        true
    }
    fn reg_lookup(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> {
        Ok((kind == RegKind::Role && (name == "postgres" || name == "\"postgres\"")).then_some(ROLE_POSTGRES))
    }
    fn reg_name(&self, kind: RegKind, oid: Oid) -> Option<String> {
        (kind == RegKind::Role && oid == ROLE_POSTGRES).then(|| "postgres".to_string())
    }
    fn database_text(&self) -> DatabaseText {
        DatabaseText { encoding: self.encoding, ctype: Ctype::Ascii, lc_ctype: Ctype::Ascii, icu: self.collation.is_some() }
    }
    fn text_order(&self) -> TextOrder<'_> {
        match &self.collation {
            Some(c) => TextOrder::Icu(c),
            None if self.encoding != encoding::UTF8 => TextOrder::Bytes(self.encoding),
            None => TextOrder::CodePoint,
        }
    }
}

fn with_ctx<R>(env: &dyn TypeEnv, f: impl FnOnce(&FuncCtx<'_>) -> R) -> R {
    let (sess, cfg) = (TestSession::default(), IoConfig::default());
    let ctx = FuncCtx { env, io: &cfg, session: &sess, arg_types: &[], result_type: TypeId::INT4, collation: 0 };
    f(&ctx)
}

fn parse(ctx: &FuncCtx<'_>, oid: Oid, text: &str) -> Datum {
    io::input(&IoCtx::new(ctx.env, ctx.io), TypeId::of(oid), text).expect("parse input")
}

fn arr(elem: Oid, items: Vec<Datum>) -> Array {
    Array::from_vec(elem, items)
}

fn hash_rec(ctx: &FuncCtx<'_>, fields: Vec<(Oid, Datum)>, seed: Option<u64>) -> Result<u64> {
    let (types, vals): (Vec<TypeId>, Vec<Datum>) = fields.into_iter().map(|(o, d)| (TypeId::of(o), d)).unzip();
    let ty = anon_record::record_type(ctx.env, types)?;
    record::hash_record_value(ctx, ty, &vals.into(), seed)
}

fn rec32(ctx: &FuncCtx<'_>, fields: Vec<(Oid, Datum)>) -> i32 {
    hash_rec(ctx, fields, None).expect("hash_record") as u32 as i32
}

fn rec64(ctx: &FuncCtx<'_>, fields: Vec<(Oid, Datum)>, seed: i64) -> i64 {
    hash_rec(ctx, fields, Some(seed as u64)).expect("hash_record_extended") as i64
}

fn arr32(ctx: &FuncCtx<'_>, a: &Array) -> i32 {
    hash_array_value_ctx(ctx, a, None).expect("hash_array") as u32 as i32
}

fn arr64(ctx: &FuncCtx<'_>, a: &Array, seed: i64) -> i64 {
    hash_array_value_ctx(ctx, a, Some(seed as u64)).expect("hash_array_extended") as i64
}

#[test]
fn hash_record_and_array_match_pg187_oracle() {
    let env = HashTestEnv::default();
    with_ctx(&env, |ctx| {
        let f4 = parse(ctx, oids::FLOAT4, "1.5");
        let num_row = vec![(oids::FLOAT4, f4.clone()), (oids::FLOAT8, parse(ctx, oids::FLOAT8, "2.5")), (oids::NUMERIC, parse(ctx, oids::NUMERIC, "3.25"))];
        assert_eq!(rec32(ctx, num_row.clone()), -1194988257);
        assert_eq!(rec64(ctx, num_row, 42), 8209932432509010971);

        let iv_ttz = vec![(oids::INTERVAL, parse(ctx, oids::INTERVAL, "1 day 2 hours")), (oids::TIMETZ, parse(ctx, oids::TIMETZ, "12:34:56+02"))];
        assert_eq!(rec32(ctx, iv_ttz.clone()), 353439913);
        assert_eq!(rec64(ctx, iv_ttz, 42), -660267384906781945);

        let cidr = parse(ctx, oids::CIDR, "10.0.0.0/8");
        let mac = parse(ctx, oids::MACADDR, "08:00:2b:01:02:03");
        let mac8 = parse(ctx, oids::MACADDR8, "08:00:2b:01:02:03:04:05");
        let net = vec![(oids::INET, parse(ctx, oids::INET, "192.168.1.1/24")), (oids::CIDR, cidr.clone()), (oids::MACADDR, mac.clone()), (oids::MACADDR8, mac8.clone())];
        assert_eq!(rec32(ctx, net.clone()), -2093263732);
        assert_eq!(rec64(ctx, net, 42), 4382260302835552841);

        let lsn = parse(ctx, oids::PG_LSN, "0/16B3748");
        let xid = parse(ctx, oids::XID, "42");
        let xid8 = parse(ctx, oids::XID8, "100");
        let cid = parse(ctx, oids::CID, "7");
        let tid = parse(ctx, oids::TID, "(1,2)");
        let sys = vec![(oids::PG_LSN, lsn.clone()), (oids::XID, xid.clone()), (oids::XID8, xid8.clone()), (oids::CID, cid.clone()), (oids::TID, tid.clone())];
        assert_eq!(rec32(ctx, sys.clone()), -503681092);
        assert_eq!(rec64(ctx, sys, 42), 4674028905105269781);

        let jb = parse(ctx, oids::JSONB, r#"{"a":1}"#);
        let oidv = parse(ctx, oids::OIDVECTOR, "1 2 3");
        assert_eq!(rec32(ctx, vec![(oids::JSONB, jb.clone()), (oids::OIDVECTOR, oidv.clone())]), -219144781);
        assert_eq!(rec64(ctx, vec![(oids::JSONB, jb.clone()), (oids::OIDVECTOR, oidv)], 42), 3121439284702316833);

        // Arrays of the newly supported built-in types.
        let iv_arr = arr(oids::INTERVAL, vec![parse(ctx, oids::INTERVAL, "1 day"), parse(ctx, oids::INTERVAL, "2 hours")]);
        assert_eq!(arr32(ctx, &iv_arr), -1280557289);
        assert_eq!(arr64(ctx, &iv_arr, 42), 7279803387996275433);
        let inet_arr = arr(oids::INET, vec![parse(ctx, oids::INET, "192.168.1.1"), parse(ctx, oids::INET, "10.0.0.1")]);
        assert_eq!(arr32(ctx, &inet_arr), 31024680);
        assert_eq!(arr64(ctx, &inet_arr, 42), 5094488247312213984);
        for (oid, val, want) in [
            (oids::CIDR, cidr, 853331046),
            (oids::MACADDR, mac, 294987901),
            (oids::MACADDR8, mac8, -445665183),
            (oids::PG_LSN, lsn, -486117215),
            (oids::XID, xid, 1509752551),
            (oids::XID8, xid8, 108199412),
            (oids::CID, cid, -978793442),
            (oids::TID, tid, -1827449941),
        ] {
            assert_eq!(arr32(ctx, &arr(oid, vec![val])), want, "oid {oid}");
        }
        let ttz_arr = arr(oids::TIMETZ, vec![parse(ctx, oids::TIMETZ, "12:34:56+02")]);
        assert_eq!(arr32(ctx, &ttz_arr), 1160876894);
        assert_eq!(arr64(ctx, &ttz_arr, 42), -8299823298931790345);

        // oidvector and int2vector.
        assert_eq!(arr32(ctx, &arr(oids::OIDVECTOR, vec![parse(ctx, oids::OIDVECTOR, "1 2")])), 456323531);
        let oidv_empty = parse(ctx, oids::OIDVECTOR, "");
        assert_eq!(rec32(ctx, vec![(oids::OIDVECTOR, oidv_empty.clone())]), -1477818771);
        assert_eq!(arr32(ctx, &arr(oids::OIDVECTOR, vec![oidv_empty])), -1477818740);
        let i2v = parse(ctx, oids::INT2VECTOR, "1 2");
        assert_eq!(rec32(ctx, vec![(oids::INT2VECTOR, i2v.clone())]), -2087800271);
        assert_eq!(rec64(ctx, vec![(oids::INT2VECTOR, i2v.clone())], 7), -6221847156874554108);
        assert_eq!(arr32(ctx, &arr(oids::INT2VECTOR, vec![i2v.clone()])), -2087800240);
        assert_eq!(arr64(ctx, &arr(oids::INT2VECTOR, vec![i2v]), 7), -6221847156874554077);

        let scalar_row = vec![
            (oids::BOOL, Datum::Bool(true)), (oids::CHAR, Datum::Char(b'a')),
            (oids::INT2, Datum::Int2(1)), (oids::INT4, Datum::Int4(2)), (oids::INT8, Datum::Int8(3)),
            (oids::DATE, parse(ctx, oids::DATE, "2024-01-02")),
            (oids::TIME, parse(ctx, oids::TIME, "03:04:05")),
            (oids::TIMESTAMP, parse(ctx, oids::TIMESTAMP, "2024-01-02 03:04:05")),
            (oids::TIMESTAMPTZ, parse(ctx, oids::TIMESTAMPTZ, "2024-01-02 03:04:05+00")),
            (oids::OID, Datum::Oid(99)), (oids::TEXT, Datum::Text("hi".into())),
            (oids::BPCHAR, Datum::Text("ab  ".into())),
            (oids::BYTEA, Datum::Bytea(vec![0xde, 0xad, 0xbe, 0xef])),
            (oids::UUID, parse(ctx, oids::UUID, "550e8400-e29b-41d4-a716-446655440000")),
        ];
        assert_eq!(rec32(ctx, scalar_row), 2114841742);

        // Anonymous record (no field_types stamp) covering Float4, Interval, Jsonb.
        let anon_vals = vec![f4, parse(ctx, oids::INTERVAL, "1 day"), jb];
        assert_eq!(record::hash_record_value(ctx, TypeId::RECORD, &anon_vals.into(), None).unwrap() as u32 as i32, -1555326320);

        // Context-based entry points handle intervals and empty oidvector consistently.
        let env_iv = arr(oids::INTERVAL, vec![parse(ctx, oids::INTERVAL, "1 day"), parse(ctx, oids::INTERVAL, "2 hours")]);
        assert_eq!(hash_array_value_ctx(ctx, &env_iv, None).unwrap() as u32 as i32, -1280557289);
        assert_eq!(hash_element_ctx(ctx, oids::OIDVECTOR, &parse(ctx, oids::OIDVECTOR, ""), None).unwrap() as u32 as i32, -1477818771);
    });
}

#[test]
fn hash_aclitem_matches_pg187_oracle() {
    let env = HashTestEnv::default();
    with_ctx(&env, |ctx| {
        let plain = parse(ctx, oids::ACLITEM, "=r/postgres");
        let grantopt = parse(ctx, oids::ACLITEM, "postgres=ar*w/postgres");
        let nograntopt = parse(ctx, oids::ACLITEM, "postgres=arw/postgres");

        assert_eq!(rec32(ctx, vec![(oids::ACLITEM, plain.clone())]), 12);
        // PG 18.7 acl.c:790: seed == 0 returns sum directly without mixing.
        assert_eq!(rec64(ctx, vec![(oids::ACLITEM, plain.clone())], 0), 12);
        assert_eq!(rec64(ctx, vec![(oids::ACLITEM, plain.clone())], 42), 4963774773280142755);

        assert_eq!(rec32(ctx, vec![(oids::ACLITEM, grantopt.clone())]), 27);
        assert_eq!(rec64(ctx, vec![(oids::ACLITEM, grantopt.clone())], 0), 27);
        assert_eq!(rec64(ctx, vec![(oids::ACLITEM, grantopt.clone())], 42), 4658530679620246983);
        assert_eq!(rec32(ctx, vec![(oids::ACLITEM, nograntopt)]), 27);

        let acl_arr = arr(oids::ACLITEM, vec![plain, grantopt]);
        assert_eq!(arr32(ctx, &acl_arr), 1360);
        assert_eq!(arr64(ctx, &acl_arr, 7), 2218986170586298268);
    });
}

#[test]
fn hash_composites_and_jsonb_arrays_match_pg187_oracle() {
    let env = HashTestEnv::default();
    with_ctx(&env, |ctx| {
        let c1 = Datum::record(vec![Datum::Int4(1), Datum::Text("x".into())]);
        let c2 = Datum::record(vec![Datum::Int4(2), Datum::Text("y".into())]);
        assert_eq!(record::hash_record_value(ctx, TypeId::of(COMP_H), c1.as_record().unwrap(), None).unwrap() as u32 as i32, -2147341821);
        assert_eq!(record::hash_record_value(ctx, TypeId::of(COMP_H), c1.as_record().unwrap(), Some(7)).unwrap() as i64, 6202574138815055130);
        let comp_arr = arr(COMP_H, vec![c1.clone(), c2]);
        assert_eq!(arr32(ctx, &comp_arr), -1301171728);
        assert_eq!(arr64(ctx, &comp_arr, 7), 2469830512849674430);

        let nested = vec![(COMP_H, c1), (oids::INTERVAL, parse(ctx, oids::INTERVAL, "1 day")), (oids::INET, parse(ctx, oids::INET, "192.168.1.1/24"))];
        assert_eq!(rec32(ctx, nested.clone()), -1545743882);
        assert_eq!(rec64(ctx, nested, 42), -1462159122309376071);

        let jb1 = parse(ctx, oids::JSONB, r#"{"a":1}"#);
        let jb_arr = Datum::array(arr(oids::JSONB, vec![jb1.clone(), parse(ctx, oids::JSONB, r#"{"b":2}"#)]));
        assert_eq!(rec32(ctx, vec![(oids::JSONB_ARRAY, jb_arr.clone())]), 212469362);
        assert_eq!(rec64(ctx, vec![(oids::JSONB_ARRAY, jb_arr)], 7), 585598158872647922);

        let cj_arr = arr(COMP_J, vec![Datum::record(vec![Datum::Int4(1), jb1]), Datum::record(vec![Datum::Int4(2), Datum::Null])]);
        assert_eq!(arr32(ctx, &cj_arr), 2039899751);
        assert_eq!(arr64(ctx, &cj_arr, 7), -5057894737836285020);

        let iv = parse(ctx, oids::INTERVAL, "1 day");
        assert_eq!(rec32(ctx, vec![(DOM_INTERVAL, iv.clone())]), rec32(ctx, vec![(oids::INTERVAL, iv)]));
    });
}

#[test]
fn unhashable_types_and_domains_return_42883() {
    let env = HashTestEnv::default();
    with_ctx(&env, |ctx| {
        for (oid, name) in [
            (oids::JSON, "json"), (oids::XML, "xml"), (oids::BIT, "bit"), (oids::VARBIT, "bit varying"),
            (oids::MONEY, "money"), (oids::POINT, "point"), (oids::LSEG, "lseg"), (oids::PATH, "path"),
            (oids::BOX, "box"), (oids::POLYGON, "polygon"), (oids::LINE, "line"), (oids::CIRCLE, "circle"),
            (oids::TSVECTOR, "tsvector"), (oids::TSQUERY, "tsquery"), (oids::TXID_SNAPSHOT, "txid_snapshot"),
            (oids::REFCURSOR, "refcursor"), (oids::JSONPATH, "jsonpath"), (oids::PG_SNAPSHOT, "pg_snapshot"),
            (oids::GTSVECTOR, "gtsvector"), (oids::PG_BRIN_BLOOM_SUMMARY, "pg_brin_bloom_summary"),
            (oids::PG_BRIN_MINMAX_MULTI_SUMMARY, "pg_brin_minmax_multi_summary"),
            (DOM_JSON, "dj"),
        ] {
            let err = hash_rec(ctx, vec![(oid, Datum::Null)], None).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION, "{name}");
            assert_eq!(err.message, format!("could not identify a hash function for type {name}"));
            let err = hash_rec(ctx, vec![(oid, Datum::Null)], Some(0)).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION, "{name} ext");
            assert_eq!(err.message, format!("could not identify an extended hash function for type {name}"));
        }
        for (arr_oid, elem_oid, name) in [
            (oids::JSONPATH_ARRAY, oids::JSONPATH, "jsonpath[]"),
            (oids::PG_SNAPSHOT_ARRAY, oids::PG_SNAPSHOT, "pg_snapshot[]"),
            (oids::REFCURSOR_ARRAY, oids::REFCURSOR, "refcursor[]"),
        ] {
            let empty_arr = Datum::array(arr(elem_oid, vec![]));
            let err = hash_rec(ctx, vec![(arr_oid, empty_arr.clone())], None).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION, "{name}");
            assert_eq!(err.message, format!("could not identify a hash function for type {name}"));
            let err = hash_rec(ctx, vec![(arr_oid, empty_arr)], Some(0)).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::UNDEFINED_FUNCTION, "{name} ext");
            assert_eq!(err.message, format!("could not identify an extended hash function for type {name}"));
        }
        for (d, name) in [(Datum::Json("1".into()), "json"), (Datum::Geo(Box::new(Geo::Point(Point { x: 1.0, y: 2.0 }))), "point")] {
            let err = record::hash_record_value(ctx, TypeId::RECORD, &vec![d].into(), None).unwrap_err();
            assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::UNDEFINED_FUNCTION, format!("could not identify a hash function for type {name}").as_str()));
        }
        let err = record::hash_record_value(ctx, TypeId::RECORD, &vec![Datum::Null].into(), None).unwrap_err();
        assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::UNDEFINED_FUNCTION, "could not identify a hash function for type unknown"));
        let rec_arr = Datum::array(arr(oids::RECORD, vec![Datum::record(vec![Datum::Int4(1)])]));
        let err = hash_rec(ctx, vec![(oids::RECORD_ARRAY, rec_arr)], None).unwrap_err();
        assert_eq!((err.sqlstate, err.message.as_str()), (SqlState::UNDEFINED_FUNCTION, "could not identify a hash function for type record[]"));
    });
}

#[test]
fn text_encoding_and_collation_behave_consistently() {
    let latin1 = HashTestEnv { encoding: encoding::LATIN1, collation: None };
    with_ctx(&latin1, |ctx| {
        let want = compare::pg_hash_bytes(&[0xe9]).unwrap() as i32;
        assert_eq!(rec32(ctx, vec![(oids::TEXT, Datum::Text("\u{e9}".into()))]), want);
        assert_eq!(rec32(ctx, vec![(oids::NAME, Datum::Text("\u{e9}".into()))]), want);
        assert_eq!(rec32(ctx, vec![(oids::BPCHAR, Datum::Text("\u{e9}  ".into()))]), want);
        assert_eq!(arr32(ctx, &arr(oids::TEXT, vec![Datum::Text("\u{e9}".into())])), 31i32.wrapping_add(want));
    });
    let nd = TextCollation::open("und-u-ks-level2", None, false).expect("icu");
    let nd_env = HashTestEnv { encoding: encoding::UTF8, collation: Some(nd) };
    with_ctx(&nd_env, |ctx| {
        assert_eq!(rec32(ctx, vec![(oids::TEXT, Datum::Text("abc".into()))]), rec32(ctx, vec![(oids::TEXT, Datum::Text("ABC".into()))]));
        assert_eq!(arr32(ctx, &arr(oids::BPCHAR, vec![Datum::Text("abc  ".into())])), arr32(ctx, &arr(oids::BPCHAR, vec![Datum::Text("ABC".into())])));
        assert_ne!(rec32(ctx, vec![(oids::NAME, Datum::Text("abc".into()))]), rec32(ctx, vec![(oids::NAME, Datum::Text("ABC".into()))]));
    });
}
