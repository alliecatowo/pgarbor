use super::*;
use crate::model::stats::KIND_HISTOGRAM;
use pgarbor_common::MemKv;
use pgarbor_types::{Datum, TypeId};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Instant;

#[test]
fn persisted_enum_tags_are_variant_names_not_discriminants() -> Result<()> {
    for (value, bytes) in [
        (ObjClass::Statistic, &b"\x01\"Statistic\""[..]),
        (ObjClass::EventTrigger, &b"\x01\"EventTrigger\""[..]),
        (ObjClass::TsDictionary, &b"\x01\"TsDictionary\""[..]),
    ] {
        assert_eq!(encode(&value)?, bytes);
        assert_eq!(decode::<ObjClass>(b"extension", bytes)?, value);
    }
    for (value, bytes) in [
        (TriggerEvent::Update, &b"\x01\"Update\""[..]),
        (TriggerEvent::Delete, &b"\x01\"Delete\""[..]),
    ] {
        assert_eq!(encode(&value)?, bytes);
        assert_eq!(decode::<TriggerEvent>(b"trigger", bytes)?, value);
    }
    Ok(())
}

#[test]
fn row_versions_are_stored_before_the_value() {
    let mut kv = MemKv::default();
    let ns = |oid| CatalogObject::Namespace(Namespace { oid, name: "s".into(), owner: 10, acl: None });
    let by = RowVersion { xmin: 700, cid: 300 };
    put_object(&mut kv, &ns(16384)).unwrap();
    put_object_version(&mut kv, &ns(16385), Some(&ObjectVersions::created(by))).unwrap();
    let key = DescriptionKey { objoid: 16384, classoid: 2615, objsubid: 0 };
    put_description_version(&mut kv, &key, "hi", Some(by)).unwrap();
    let d = load_data(&kv).unwrap();
    assert_eq!(d.namespaces.len(), 2);
    assert_eq!(d.versions.objects.get(&(16384, ObjKind::Namespace)), None);
    assert_eq!(d.versions.objects.get(&(16385, ObjKind::Namespace)), Some(&ObjectVersions::created(by)));
    assert_eq!(d.versions.comments.get(&key), Some(&by));
    assert_eq!(d.descriptions.get(&key).map(String::as_str), Some("hi"));
    assert!(decode::<String>(b"k", &[FORMAT_V2, 0x80]).is_err());
}

#[test]
fn store_and_load() {
    let mut kv = MemKv::default();
    let ns = Namespace { oid: 16384, name: "s".into(), owner: 10, acl: None };
    put_object(&mut kv, &CatalogObject::Namespace(ns.clone())).unwrap();
    put_description(&mut kv, &DescriptionKey { objoid: 16384, classoid: 2615, objsubid: 0 }, "hi").unwrap();
    let d = load_data(&kv).unwrap();
    assert_eq!(d.namespaces.get(&16384), Some(&ns));
    assert_eq!(d.descriptions.len(), 1);
    assert!(decode::<String>(b"k", &[9, b'"', b'"']).is_err());
}

fn sample_relation(oid: u32, col_count: usize) -> Relation {
    let columns = (1..=col_count)
        .map(|i| {
            let (ty, coll) = match i % 4 {
                0 => (TypeId::new(23, -1), 0),
                1 => (TypeId::new(25, -1), 100),
                2 => (TypeId::new(1184, -1), 0),
                _ => (TypeId::new(1700, (10 << 16) | (2 + 4)), 0),
            };
            let mut col = Column::new(i as i16, format!("col_{i}"), ty, coll);
            col.not_null = i == 1;
            col.stat_target = (i % 5 == 0).then_some(100);
            col
        })
        .collect();
    Relation {
        oid,
        name: format!("tbl_{oid}"),
        namespace: 2200,
        kind: RelKind::Table,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: crate::ddl::spec::OnCommitAction::default(),
        columns,
        filenode: 0,
        rowtype: oid + 1,
        array_type: oid + 2,
        array_type_name: None,
        options: vec!["fillfactor=80".into()],
        acl: None,
        replica_identity: ReplicaIdentity::Default,
        row_security: false,
        force_row_security: false,
        view: None,
        partition_key: None,
        partition_of: None,
        detach_pending: false,
        inherits: Vec::new(),
        of_type: None,
        access_method: 0,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        toast: None,
        had_subclass: false,
        had_index: false,
        tablespace: 0,
        system_acls: Vec::new(),
        had_trigger: false,
    }
}

#[test]
fn pb1_roundtrips_all_catalog_object_shapes_and_versions() -> Result<()> {
    let rel = sample_relation(16384, 12);
    let ns = Namespace { oid: 2200, name: "public".into(), owner: 10, acl: None };
    let seq = Sequence {
        oid: 16400,
        name: "s1".into(),
        namespace: 2200,
        owner: 10,
        type_oid: 20,
        increment: 1,
        min: 1,
        max: i64::MAX,
        start: 1,
        cache: 1,
        cycle: false,
        owned_by: Some((16384, 1)),
        identity: true,
        persistence: Persistence::Permanent,
        acl: None,
        column_acls: Default::default(),
    };
    let mut stats = RelationStats::new(16384);
    stats.pages = 42;
    stats.tuples = 0.1;
    stats.columns.push(ColumnStats {
        attnum: 1,
        inherited: false,
        null_frac: 1.0 / 3.0,
        width: 8,
        distinct: -0.7,
        slots: vec![StatSlot {
            kind: KIND_HISTOGRAM,
            op: 97,
            collation: 0,
            numbers: vec![0.1, f32::MIN_POSITIVE, f32::NAN],
            value_type: 701,
            values: vec![Datum::Float8(f64::NAN), Datum::Float8(-0.0), Datum::Text("a\"\né".into())],
        }],
    });
    let ver = ObjectVersions::created(RowVersion { xmin: 901, cid: 7 });

    for obj in [
        CatalogObject::Namespace(ns),
        CatalogObject::Relation(rel),
        CatalogObject::Sequence(seq),
        CatalogObject::Stats(std::sync::Arc::new(stats)),
    ] {
        let plain = encode_object(&obj)?;
        assert!(plain.starts_with(PB1_MAGIC));
        let versioned = with_versions(plain.clone(), Some(&ver));
        assert!(versioned.starts_with(PB1_MAGIC));
        assert_eq!(versioned[4], FLAG_HAS_VERSIONS);
        let back = decode_object(obj.kind(), b"k", &plain)?;
        let back_v = decode_object(obj.kind(), b"k", &versioned)?;
        let (got_ver, _) = split_row(&versioned)?;
        assert_eq!(got_ver, Some(ver.clone()));
        match (&obj, &back, &back_v) {
            (CatalogObject::Stats(a), CatalogObject::Stats(b), CatalogObject::Stats(c)) => {
                // Compare encoded bytes because NaN != NaN.
                assert_eq!(encode_pb1(&**b)?, encode_pb1(&**a)?);
                assert_eq!(encode_pb1(&**c)?, encode_pb1(&**a)?);
            }
            _ => {
                assert_eq!(&back, &obj);
                assert_eq!(&back_v, &obj);
            }
        }
    }
    Ok(())
}

#[test]
fn legacy_json_v1_v2_and_bare_objects_still_decode() -> Result<()> {
    let rel = sample_relation(16384, 6);
    let obj = CatalogObject::Relation(rel.clone());
    let by = RowVersion { xmin: 700, cid: 3 };
    let v1 = encode(&rel)?;
    assert_eq!(v1[0], FORMAT_V1);
    let v2 = with_versions(v1.clone(), Some(&ObjectVersions::created(by)));
    assert_eq!(v2[0], FORMAT_V2);
    let bare = serde_json::to_vec(&rel).map_err(|e| PgError::internal(e.to_string()))?;
    assert_eq!(bare[0], b'{');

    assert_eq!(decode_object(ObjKind::Relation, b"r", &v1)?, obj);
    assert_eq!(decode_object(ObjKind::Relation, b"r", &v2)?, obj);
    assert_eq!(decode_object(ObjKind::Relation, b"r", &bare)?, obj);
    let (got_ver, _) = split_row(&v2)?;
    assert_eq!(got_ver, Some(ObjectVersions::created(by)));
    let (no_ver, _) = split_row(&bare)?;
    assert_eq!(no_ver, None);
    Ok(())
}

#[test]
fn pb1_handles_edge_cases_maps_options_and_unknown_fields() -> Result<()> {
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Old {
        a: i64,
        b: Option<Option<i32>>,
        #[serde(skip_serializing_if = "Vec::is_empty", default)]
        extra: Vec<String>,
        m: BTreeMap<i16, String>,
        c: char,
        bytes: Vec<u8>,
    }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct New {
        a: i64,
        unknown_nested: BTreeMap<String, Vec<u64>>,
        b: Option<Option<i32>>,
        m: BTreeMap<i16, String>,
        c: char,
        bytes: Vec<u8>,
        #[serde(default)]
        added: bool,
    }
    let mut m = BTreeMap::new();
    m.insert(-5, "neg".into());
    m.insert(0, "a".repeat(80));
    let mut unknown_nested = BTreeMap::new();
    unknown_nested.insert("x_new_key_1".into(), vec![0, 1, 15, 16, u64::MAX]);
    let n = New {
        a: i64::MIN,
        unknown_nested,
        b: Some(None),
        m: m.clone(),
        c: '🦀',
        bytes: (0u8..=40).collect(),
        added: true,
    };
    let encoded = encode_pb1(&n)?;
    let decoded_old: Old = decode(b"k", &encoded)?;
    assert_eq!(decoded_old.a, i64::MIN);
    assert_eq!(decoded_old.b, Some(None));
    assert_eq!(decoded_old.m, m);
    assert_eq!(decoded_old.c, '🦀');
    assert_eq!(decoded_old.bytes, (0u8..=40).collect::<Vec<u8>>());

    // Forward compat: Old -> New fills `added` default.
    let back_new: New = decode(b"k", &encoded)?;
    assert_eq!(back_new, n);

    // Over 112 distinct interned keys exercise non-small T_KEY_REF.
    let mut many_keys = BTreeMap::new();
    for i in 0..130usize {
        many_keys.insert(format!("k{i}"), i as u32);
    }
    let many = vec![many_keys];
    let enc_many = encode_pb1(&many)?;
    assert_eq!(decode::<Vec<BTreeMap<String, u32>>>(b"k", &enc_many)?, many);
    // Struct variant with 130 static field keys via serde::Serialize.
    struct ManyKeys;
    impl Serialize for ManyKeys {
        fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
            use serde::ser::SerializeStruct;
            const KEYS: [&str; 120] = [
                "f000","f001","f002","f003","f004","f005","f006","f007","f008","f009",
                "f010","f011","f012","f013","f014","f015","f016","f017","f018","f019",
                "f020","f021","f022","f023","f024","f025","f026","f027","f028","f029",
                "f030","f031","f032","f033","f034","f035","f036","f037","f038","f039",
                "f040","f041","f042","f043","f044","f045","f046","f047","f048","f049",
                "f050","f051","f052","f053","f054","f055","f056","f057","f058","f059",
                "f060","f061","f062","f063","f064","f065","f066","f067","f068","f069",
                "f070","f071","f072","f073","f074","f075","f076","f077","f078","f079",
                "f080","f081","f082","f083","f084","f085","f086","f087","f088","f089",
                "f090","f091","f092","f093","f094","f095","f096","f097","f098","f099",
                "f100","f101","f102","f103","f104","f105","f106","f107","f108","f109",
                "f110","f111","f112","f113","f114","f115","f116","f117","f118","f119",
            ];
            let mut st = s.serialize_struct("ManyKeys", KEYS.len() * 2)?;
            for (i, k) in KEYS.iter().enumerate() {
                st.serialize_field(k, &(i as u32))?;
            }
            for (i, k) in KEYS.iter().enumerate() {
                st.serialize_field(k, &(i as u32))?;
            }
            st.end()
        }
    }
    let enc_120 = encode_pb1(&ManyKeys)?;
    assert!(enc_120.contains(&0x11), "expected non-small T_KEY_REF (0x11) for key >= 112");
    let back_120: serde_json::Value = decode(b"k", &enc_120)?;
    assert_eq!(back_120["f119"], serde_json::json!(119));
    Ok(())
}

#[test]
fn pb1_rejects_all_corrupt_and_truncated_inputs() {
    let rel = sample_relation(16384, 5);
    let valid = encode_pb1(&rel).unwrap();
    // Every strict prefix must fail closed without panicking.
    for len in 0..valid.len() {
        assert!(decode_object(ObjKind::Relation, b"r", &valid[..len]).is_err(), "accepted prefix len={len}");
    }
    // Trailing byte rejected.
    let mut trailing = valid.clone();
    trailing.push(0);
    assert!(decode_object(ObjKind::Relation, b"r", &trailing).is_err());

    for bad in [
        &[][..],
        &[0x00][..],
        b"\x00PB2\x00\x00",
        b"\x00PB1",
        b"\x00PB1\x02\x00",        // unknown flag bit
        b"\x00PB1\x01\x80",        // truncated ObjectVersions
        b"\x00PB1\x00\x1f",        // reserved tag
        b"\x00PB1\x00\x0f",        // unexpected T_END
        b"\x00PB1\x00\x0d",        // unterminated SeqOpen
        b"\x00PB1\x00\x0e",        // unterminated MapOpen
        b"\x00PB1\x00\x51\xff",    // invalid UTF-8
        b"\x00PB1\x00\x11\x00",    // KeyRef out of bounds
        b"\x00PB1\x00\x07\x80\x80\x44", // invalid unicode scalar 0x110000
        b"\x00PB1\x00\x08\xff\xff\xff\xff\x0f", // huge length > remaining
        b"\x00PB1\x00\x03\x80\x80\x80\x80\x80\x80\x80\x80\x80\x02", // varint overflow
        b"\x00PB1\x00\x03\x80\x80\x80\x80\x80\x80\x80\x80\x80\x80\x00", // varint too long
    ] {
        assert!(decode::<serde_json::Value>(b"bad", bad).is_err(), "accepted {bad:?}");
    }
    // Excessive nesting depth rejected.
    let mut deep = Vec::from(*PB1_MAGIC);
    deep.push(0);
    deep.extend(std::iter::repeat_n(0x31u8, 200)); // SmallSeq(1) * 200
    deep.push(0x00);
    assert!(decode::<serde_json::Value>(b"deep", &deep).is_err());
}

#[test]
fn benchmark_500_tables_json_vs_pb1() -> Result<()> {
    let tables: Vec<Relation> = (0..500u32).map(|i| sample_relation(16384 + i * 16, 12)).collect();
    let t0 = Instant::now();
    let json_rows: Vec<Vec<u8>> = tables.iter().map(encode).collect::<Result<_>>()?;
    let json_enc_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let json_bytes: usize = json_rows.iter().map(Vec::len).sum();

    let t1 = Instant::now();
    let json_back: Vec<Relation> = json_rows.iter().map(|b| decode(b"r", b)).collect::<Result<_>>()?;
    let json_dec_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let t2 = Instant::now();
    let pb1_rows: Vec<Vec<u8>> = tables.iter().map(encode_pb1).collect::<Result<_>>()?;
    let pb1_enc_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let pb1_bytes: usize = pb1_rows.iter().map(Vec::len).sum();

    let t3 = Instant::now();
    let pb1_back: Vec<Relation> = pb1_rows.iter().map(|b| decode(b"r", b)).collect::<Result<_>>()?;
    let pb1_dec_ms = t3.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(json_back, tables);
    assert_eq!(pb1_back, tables);
    assert!(pb1_bytes < json_bytes, "expected pb1 ({pb1_bytes}) < json ({json_bytes})");
    eprintln!(
        "BENCH_500_TABLES json={json_bytes}B (enc={json_enc_ms:.2}ms dec={json_dec_ms:.2}ms) pb1={pb1_bytes}B (enc={pb1_enc_ms:.2}ms dec={pb1_dec_ms:.2}ms) ratio={:.2}x",
        json_bytes as f64 / pb1_bytes as f64
    );
    Ok(())
}
