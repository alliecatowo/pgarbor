//! Catalog row values and whole-catalog load/store. Fully implemented, FROZEN (on-disk v1).
//!
//! Value format of every space-1 row: `[FORMAT_V1 = 0x01]` followed by the `serde_json`
//! serialization of the model struct (`Namespace`, `Relation`, ...; a description value is a JSON
//! string), or `[FORMAT_V2 = 0x02]`, the versions of the catalog rows the value stands for
//! (`row_versions::ObjectVersions`) and the same JSON. Unknown leading byte → XX001 `unsupported catalog row format version N` (fail closed).
//! Undecodable JSON → XX001 `corrupt catalog row <key hex>: <serde error>`.
//! Evolution rule: new struct fields must be `#[serde(default)]`; renames/removals need a new
//! format version byte plus a migration (amendment).
use super::keys::{self, CatalogKey};
use crate::data::CatalogData;
use crate::model::*;
use crate::row_versions::{ObjectVersions, RowVersion};
use pgarbor_common::{KvRead, KvWrite, PgError, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;

/// Row format version byte: the value alone.
pub const FORMAT_V1: u8 = 1;
/// Row format version byte: the versions of the object's catalog rows, then the value as in [`FORMAT_V1`].
pub const FORMAT_V2: u8 = 2;

/// Encode a value as `[FORMAT_V1] + json`.
pub fn encode<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    let mut out = vec![FORMAT_V1];
    serde_json::to_writer(&mut out, v).map_err(|e| PgError::internal(format!("cannot encode catalog row: {e}")))?;
    Ok(out)
}

/// Decode a value written by [`encode`]. `key` is used only for error messages.
pub fn decode<T: DeserializeOwned>(key: &[u8], bytes: &[u8]) -> Result<T> {
    let (_, value) = split(bytes)?;
    serde_json::from_slice(value).map_err(|e| {
        PgError::corruption(format!(
            "corrupt catalog row {}: {e}",
            key.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ))
    })
}

/// The row versions of a stored value, if it has them, and its JSON text.
fn split(bytes: &[u8]) -> Result<(Option<ObjectVersions>, &[u8])> {
    match bytes.split_first() {
        Some((&FORMAT_V1, value)) => Ok((None, value)),
        Some((&FORMAT_V2, mut rest)) => {
            let versions = ObjectVersions::decode(&mut rest)?;
            Ok((Some(versions), rest))
        }
        Some((v, _)) => Err(PgError::corruption(format!("unsupported catalog row format version {v}"))),
        None => Err(PgError::corruption("empty catalog row")),
    }
}

/// Puts `versions` before a value written by [`encode`].
fn with_versions(value: Vec<u8>, versions: Option<&ObjectVersions>) -> Vec<u8> {
    let Some(versions) = versions else { return value };
    let mut out = vec![FORMAT_V2];
    versions.encode(&mut out);
    out.extend_from_slice(&value[1..]);
    out
}

/// Encode an object's value bytes.
pub fn encode_object(obj: &CatalogObject) -> Result<Vec<u8>> {
    match obj {
        CatalogObject::Namespace(o) => encode(o),
        CatalogObject::Relation(o) => encode(o),
        CatalogObject::Index(o) => encode(o),
        CatalogObject::Sequence(o) => encode(o),
        CatalogObject::Type(o) => encode(o),
        CatalogObject::Constraint(o) => encode(o),
        CatalogObject::Function(o) => encode(o),
        CatalogObject::Role(o) => encode(o),
        CatalogObject::RoleMembership(o) => encode(o),
        CatalogObject::Tablespace(o) => encode(o),
        CatalogObject::ParameterAcl(o) => encode(o),
        CatalogObject::ReplicationOrigin(o) => encode(o),
        CatalogObject::Database(o) => encode(o),
        CatalogObject::Trigger(v) => encode(v),
        CatalogObject::Ext(o) => encode(o),
        CatalogObject::Stats(o) => encode(&**o),
    }
}

/// Decode an object of `kind` from its value bytes.
pub fn decode_object(kind: ObjKind, key: &[u8], bytes: &[u8]) -> Result<CatalogObject> {
    Ok(match kind {
        ObjKind::Namespace => CatalogObject::Namespace(decode(key, bytes)?),
        ObjKind::Relation => CatalogObject::Relation(decode(key, bytes)?),
        ObjKind::Index => CatalogObject::Index(decode(key, bytes)?),
        ObjKind::Sequence => CatalogObject::Sequence(decode(key, bytes)?),
        ObjKind::Type => CatalogObject::Type(decode(key, bytes)?),
        ObjKind::Constraint => CatalogObject::Constraint(decode(key, bytes)?),
        ObjKind::Function => CatalogObject::Function(decode(key, bytes)?),
        ObjKind::Role => CatalogObject::Role(decode(key, bytes)?),
        ObjKind::RoleMembership => CatalogObject::RoleMembership(decode(key, bytes)?),
        ObjKind::Tablespace => CatalogObject::Tablespace(decode(key, bytes)?),
        ObjKind::ParameterAcl => CatalogObject::ParameterAcl(decode(key, bytes)?),
        ObjKind::ReplicationOrigin => CatalogObject::ReplicationOrigin(decode(key, bytes)?),
        ObjKind::Database => CatalogObject::Database(decode(key, bytes)?),
        ObjKind::Trigger => CatalogObject::Trigger(decode(key, bytes)?),
        ObjKind::Ext | ObjKind::Subscription => CatalogObject::Ext(decode(key, bytes)?),
        ObjKind::Stats => CatalogObject::Stats(std::sync::Arc::new(decode(key, bytes)?)),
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
                let obj = decode_object(kind, &k, &v)?;
                if obj.oid() != oid {
                    return Err(PgError::corruption(format!("catalog row key/oid mismatch for {kind:?} {oid}")));
                }
                data.insert(obj);
                if let (Some(versions), _) = split(&v)? {
                    data.versions.objects.insert((oid, kind), versions);
                }
            }
            CatalogKey::Description(d) => {
                let text: String = decode(&k, &v)?;
                if let (Some(versions), _) = split(&v)? {
                    data.versions.comments.insert(d, versions.main());
                }
                data.descriptions.insert(d, text);
            }
            CatalogKey::SecLabel(l) => {
                let label: String = decode(&k, &v)?;
                if let (Some(versions), _) = split(&v)? {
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
    use pgarbor_common::MemKv;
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
        // Written by an older version, and by this one.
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
}
