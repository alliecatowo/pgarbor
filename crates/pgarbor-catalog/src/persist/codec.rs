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
#[path = "codec_tests.rs"]
mod tests;
