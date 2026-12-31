//! Catalog row values and whole-catalog load/store.
//!
//! Value format of every space-1 row (auto-detected on decode):
//! - `b"\x00PB1"` (`FORMAT_V3` / `pb1`): `[magic 4B] [flags u8] [ObjectVersions?] [pb1 payload]`.
//!   Written by [`encode_object`], [`encode_pb1`], and [`encode_pb1_version`].
//! - `[FORMAT_V1 = 0x01]`: followed by the `serde_json` serialization of the model struct
//!   (a description/seclabel value is a JSON string). Written by [`encode`].
//! - `[FORMAT_V2 = 0x02]`: followed by `row_versions::ObjectVersions` and the same JSON.
//! - Bare legacy JSON (`bytes.first() == Some(&b'{')`): raw JSON object with no version header.
//!
//! Unknown leading byte (or `0x00` not followed by `b"PB1"`) → XX001
//! `unsupported catalog row format version N` (fail closed).
//! Undecodable payload → XX001 `corrupt catalog row <key hex>: <codec error>`.
//! Evolution rule: new struct fields must be `#[serde(default)]`; renames/removals need a new
//! format version plus a migration (amendment `contracts/amendments/catalog-binary-persist.md`).
use super::keys::{self, CatalogKey};
use super::pb1::{self, FLAG_HAS_VERSIONS, FORMAT_V3_PREFIX, PB1_MAGIC};
use crate::data::CatalogData;
use crate::model::*;
use crate::row_versions::{ObjectVersions, RowVersion};
use pgarbor_common::{KvRead, KvWrite, PgError, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Row format version byte: the value alone (JSON).
pub const FORMAT_V1: u8 = 1;
/// Row format version byte: the versions of the object's catalog rows, then the value as in [`FORMAT_V1`].
pub const FORMAT_V2: u8 = 2;
/// Leading byte of `FORMAT_V3` (`PB1` binary rows, full magic header [`PB1_MAGIC`]).
pub const FORMAT_V3: u8 = FORMAT_V3_PREFIX;

enum RowPayload<'a> {
    Json(&'a [u8]),
    Pb1(&'a [u8]),
}

/// Encode a value as `[FORMAT_V1] + json`.
pub fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    let mut out = vec![FORMAT_V1];
    serde_json::to_writer(&mut out, v).map_err(|e| PgError::internal(format!("cannot encode catalog row: {e}")))?;
    Ok(out)
}

/// Encode a value as `[PB1_MAGIC] [flags = 0] [pb1 payload]`.
pub fn encode_pb1<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    encode_pb1_version(v, None)
}

/// Encode a value as `[PB1_MAGIC] [flags] [versions?] [pb1 payload]`.
pub fn encode_pb1_version<T: Serialize>(v: &T, versions: Option<&ObjectVersions>) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(PB1_MAGIC);
    match versions {
        Some(ver) => {
            out.push(FLAG_HAS_VERSIONS);
            ver.encode(&mut out);
        }
        None => out.push(0),
    }
    pb1::to_vec_into(&mut out, v).map_err(|e| PgError::internal(format!("cannot encode catalog row (pb1): {e}")))?;
    Ok(out)
}

fn corrupt_row(key: &[u8], err: impl std::fmt::Display) -> PgError {
    let mut hex = String::with_capacity(key.len() * 2);
    for b in key {
        let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
    }
    PgError::corruption(format!("corrupt catalog row {hex}: {err}"))
}

fn decode_payload<T: DeserializeOwned>(key: &[u8], payload: RowPayload<'_>) -> Result<T> {
    match payload {
        RowPayload::Json(value) => serde_json::from_slice(value).map_err(|e| corrupt_row(key, e)),
        RowPayload::Pb1(value) => pb1::from_slice(value).map_err(|e| corrupt_row(key, e)),
    }
}

/// Decode a value written by [`encode`], [`encode_pb1`], [`encode_pb1_version`], or legacy JSON.
/// `key` is used only for error messages.
pub fn decode<T: DeserializeOwned>(key: &[u8], bytes: &[u8]) -> Result<T> {
    let (_, payload) = split_row(bytes)?;
    decode_payload(key, payload)
}

/// The row versions of a stored value, if it has them, and its encoded payload.
fn split_row(bytes: &[u8]) -> Result<(Option<ObjectVersions>, RowPayload<'_>)> {
    if let Some(rest) = bytes.strip_prefix(PB1_MAGIC) {
        let Some((&flags, mut rest)) = rest.split_first() else {
            return Err(PgError::corruption("truncated catalog row pb1 header"));
        };
        if flags & !FLAG_HAS_VERSIONS != 0 {
            return Err(PgError::corruption(format!("unsupported catalog row pb1 flags 0x{flags:02x}")));
        }
        let versions = if flags & FLAG_HAS_VERSIONS != 0 {
            Some(ObjectVersions::decode(&mut rest)?)
        } else {
            None
        };
        return Ok((versions, RowPayload::Pb1(rest)));
    }
    match bytes.split_first() {
        Some((&FORMAT_V1, value)) => Ok((None, RowPayload::Json(value))),
        Some((&FORMAT_V2, mut rest)) => {
            let versions = ObjectVersions::decode(&mut rest)?;
            Ok((Some(versions), RowPayload::Json(rest)))
        }
        Some((&b'{', _)) => Ok((None, RowPayload::Json(bytes))),
        Some((v, _)) => Err(PgError::corruption(format!("unsupported catalog row format version {v}"))),
        None => Err(PgError::corruption("empty catalog row")),
    }
}

/// Puts `versions` before a value written by [`encode`] or [`encode_pb1`].
fn with_versions(value: Vec<u8>, versions: Option<&ObjectVersions>) -> Vec<u8> {
    let Some(versions) = versions else { return value };
    if let Some(rest) = value.strip_prefix(PB1_MAGIC) {
        let mut out = Vec::with_capacity(value.len() + 16);
        out.extend_from_slice(PB1_MAGIC);
        out.push(FLAG_HAS_VERSIONS);
        versions.encode(&mut out);
        if rest.len() > 1 {
            out.extend_from_slice(&rest[1..]);
        }
        return out;
    }
    let mut out = vec![FORMAT_V2];
    versions.encode(&mut out);
    if value.len() > 1 {
        out.extend_from_slice(&value[1..]);
    }
    out
}

/// Encode an object's value bytes (`FORMAT_V3` / `PB1`).
pub fn encode_object(obj: &CatalogObject) -> Result<Vec<u8>> {
    match obj {
        CatalogObject::Namespace(o) => encode_pb1(o),
        CatalogObject::Relation(o) => encode_pb1(o),
        CatalogObject::Index(o) => encode_pb1(o),
        CatalogObject::Sequence(o) => encode_pb1(o),
        CatalogObject::Type(o) => encode_pb1(o),
        CatalogObject::Constraint(o) => encode_pb1(o),
        CatalogObject::Function(o) => encode_pb1(o),
        CatalogObject::Role(o) => encode_pb1(o),
        CatalogObject::RoleMembership(o) => encode_pb1(o),
        CatalogObject::Tablespace(o) => encode_pb1(o),
        CatalogObject::ParameterAcl(o) => encode_pb1(o),
        CatalogObject::ReplicationOrigin(o) => encode_pb1(o),
        CatalogObject::Database(o) => encode_pb1(o),
        CatalogObject::Trigger(v) => encode_pb1(v),
        CatalogObject::Ext(o) => encode_pb1(o),
        CatalogObject::Stats(o) => encode_pb1(&**o),
    }
}

/// Decode an object of `kind` from its value bytes.
pub fn decode_object(kind: ObjKind, key: &[u8], bytes: &[u8]) -> Result<CatalogObject> {
    let (_, payload) = split_row(bytes)?;
    decode_object_payload(kind, key, payload)
}

fn decode_object_payload(kind: ObjKind, key: &[u8], payload: RowPayload<'_>) -> Result<CatalogObject> {
    Ok(match kind {
        ObjKind::Namespace => CatalogObject::Namespace(decode_payload(key, payload)?),
        ObjKind::Relation => CatalogObject::Relation(decode_payload(key, payload)?),
        ObjKind::Index => CatalogObject::Index(decode_payload(key, payload)?),
        ObjKind::Sequence => CatalogObject::Sequence(decode_payload(key, payload)?),
        ObjKind::Type => CatalogObject::Type(decode_payload(key, payload)?),
        ObjKind::Constraint => CatalogObject::Constraint(decode_payload(key, payload)?),
        ObjKind::Function => CatalogObject::Function(decode_payload(key, payload)?),
        ObjKind::Role => CatalogObject::Role(decode_payload(key, payload)?),
        ObjKind::RoleMembership => CatalogObject::RoleMembership(decode_payload(key, payload)?),
        ObjKind::Tablespace => CatalogObject::Tablespace(decode_payload(key, payload)?),
        ObjKind::ParameterAcl => CatalogObject::ParameterAcl(decode_payload(key, payload)?),
        ObjKind::ReplicationOrigin => CatalogObject::ReplicationOrigin(decode_payload(key, payload)?),
        ObjKind::Database => CatalogObject::Database(decode_payload(key, payload)?),
        ObjKind::Trigger => CatalogObject::Trigger(decode_payload(key, payload)?),
        ObjKind::Ext | ObjKind::Subscription => CatalogObject::Ext(decode_payload(key, payload)?),
        ObjKind::Stats => CatalogObject::Stats(std::sync::Arc::new(decode_payload(key, payload)?)),
        ObjKind::Description => return Err(PgError::internal("description rows are not objects")),
        ObjKind::SecLabel => return Err(PgError::internal("security label rows are not objects")),
    })
}

/// Write (insert or replace) one object row that no transaction is known for.
pub fn put_object(kv: &mut dyn KvWrite, obj: &CatalogObject) -> Result<()> {
    put_object_version(kv, obj, None)
}

/// Write (insert or replace) one object row with the versions of its catalog rows.
pub fn put_object_version(kv: &mut dyn KvWrite, obj: &CatalogObject, versions: Option<&ObjectVersions>) -> Result<()> {
    kv.put(&keys::object_key(obj.kind(), obj.oid()), &with_versions(encode_object(obj)?, versions))
}

/// Delete one object row; returns whether it existed.
pub fn delete_object(kv: &mut dyn KvWrite, kind: ObjKind, oid: pgarbor_common::Oid) -> Result<bool> {
    kv.delete(&keys::object_key(kind, oid))
}

/// Write a description (COMMENT ON). Callers delete instead of writing an empty comment
/// (PG: `COMMENT ON ... IS NULL` or `IS ''` removes it).
pub fn put_description(kv: &mut dyn KvWrite, key: &DescriptionKey, text: &str) -> Result<()> {
    put_description_version(kv, key, text, None)
}

/// [`put_description`] with the version of the comment's row.
pub fn put_description_version(
    kv: &mut dyn KvWrite,
    key: &DescriptionKey,
    text: &str,
    version: Option<RowVersion>,
) -> Result<()> {
    kv.put(&keys::description_key(key), &with_versions(encode(&text)?, version.map(ObjectVersions::created).as_ref()))
}

/// Delete a description row.
pub fn delete_description(kv: &mut dyn KvWrite, key: &DescriptionKey) -> Result<bool> {
    kv.delete(&keys::description_key(key))
}

/// Write a security label (SECURITY LABEL). Callers delete instead of writing a NULL label.
pub fn put_seclabel_version(
    kv: &mut dyn KvWrite,
    key: &SecLabelKey,
    label: &str,
    version: Option<RowVersion>,
) -> Result<()> {
    kv.put(&keys::seclabel_key(key), &with_versions(encode(&label)?, version.map(ObjectVersions::created).as_ref()))
}

/// Delete a security label row.
pub fn delete_seclabel(kv: &mut dyn KvWrite, key: &SecLabelKey) -> Result<bool> {
    kv.delete(&keys::seclabel_key(key))
}

/// Load every persisted catalog row of the branch state visible through `kv` (one prefix scan
/// of space 1). Rows are validated: key/value kind mismatch (value OID ≠ key OID) → XX001
/// `catalog row key/oid mismatch for <kind> <oid>`.
pub fn load_data(kv: &dyn KvRead) -> Result<CatalogData> {
    let mut data = CatalogData::default();
    let prefix = keys::catalog_prefix();
    for item in kv.scan_prefix(&prefix)? {
        let (k, v) = item?;
        match keys::decode_key(&k)? {
            CatalogKey::Object(kind, oid) => {
                let (versions, payload) = split_row(&v)?;
                let obj = decode_object_payload(kind, &k, payload)?;
                if obj.oid() != oid {
                    return Err(PgError::corruption(format!("catalog row key/oid mismatch for {kind:?} {oid}")));
                }
                data.insert(obj);
                if let Some(versions) = versions {
                    data.versions.objects.insert((oid, kind), versions);
                }
            }
            CatalogKey::Description(d) => {
                let (versions, payload) = split_row(&v)?;
                let text: String = decode_payload(&k, payload)?;
                if let Some(versions) = versions {
                    data.versions.comments.insert(d, versions.main());
                }
                data.descriptions.insert(d, text);
            }
            CatalogKey::SecLabel(l) => {
                let (versions, payload) = split_row(&v)?;
                let label: String = decode_payload(&k, payload)?;
                if let Some(versions) = versions {
                    data.versions.seclabels.insert(l.clone(), versions.main());
                }
                data.seclabels.insert(l, label);
            }
        }
    }
    let indexes: Vec<(pgarbor_common::Oid, pgarbor_common::Oid)> = data.indexes.values().map(|i| (i.oid, i.table)).collect();
    for (index, table) in indexes {
        if let Some(own) = data.stats.remove(&index) {
            let row = data.stats.entry(table).or_insert_with(|| std::sync::Arc::new(RelationStats::new(table)));
            super::stats::put_index_size(std::sync::Arc::make_mut(row), index, &own);
        }
    }
    data.stats_stamp = super::stats::read_stats_stamp(kv)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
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
}
