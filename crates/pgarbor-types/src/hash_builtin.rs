//! PG 18.7 built-in hash dispatch for `hash_record(_extended)` and `hash_array(_extended)`.
//!
//! Covers all 36 PostgreSQL 18.7 default hash operator classes (`pg_opclass.dat` with
//! `opcmethod => 'hash'` and `opcdefault => 't'`), delegating to the crate's existing per-type
//! hash implementations so `record`, `array`, and `range` share one exact definition.
use crate::array::Array;
use crate::compare;
use crate::context::{FuncCtx, RegKind, TypeEnv};
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::names::display_name;
use crate::{datetime, enum_type, extra_types, func, network, numeric, oids, range, record, registry, scalar, tid};
use crate::text::{collate, encoding};
use pgarbor_common::{Oid, PgError, Result, SqlState};

const JSONB_HASH: Oid = 4045;
const JSONB_HASH_EXTENDED: Oid = 3416;

#[derive(Clone, Copy)]
enum HashKind {
    Bool,
    Char,
    Int2,
    Int4,
    Int8,
    Oid,
    Tid,
    Float4,
    Float8,
    Text,
    Name,
    Bpchar,
    Bytea,
    Uuid,
    Numeric,
    Interval,
    TimeTz,
    Inet,
    MacAddr,
    MacAddr8,
    AclItem,
    OidVector,
    Jsonb,
    /// Carries the enum type: values are label text, `hashenum` hashes the label's pg_enum OID.
    Enum(Oid),
    Range,
    Array,
    /// Named composite or anonymous `record` (`typtype == b'c'` or `oids::RECORD`).
    Composite(Oid),
}

/// Built-in types with no hash operator class in PostgreSQL 18 (`hash_array` and `hash_record` raise
/// 42883 `could not identify a hash function for type ...` for them).
pub(crate) fn lacks_hash_opclass(oid: Oid) -> bool {
    matches!(
        oid,
        oids::JSON
            | oids::XML
            | oids::BIT
            | oids::VARBIT
            | oids::MONEY
            | oids::POINT
            | oids::LSEG
            | oids::PATH
            | oids::BOX
            | oids::POLYGON
            | oids::LINE
            | oids::CIRCLE
            | oids::TSVECTOR
            | oids::TSQUERY
            | oids::TXID_SNAPSHOT
    )
}

/// PG's 42883 text, which names the extended support function separately.
pub(crate) fn missing_hash_function(ty: &str, extended: bool) -> String {
    let kind = if extended { "an extended hash" } else { "a hash" };
    format!("could not identify {kind} function for type {ty}")
}

fn undefined_hash(env: &dyn TypeEnv, ty: Oid, extended: bool) -> PgError {
    PgError::new(SqlState::UNDEFINED_FUNCTION, missing_hash_function(&display_name(env, ty), extended))
}

fn hash_kind(env: &dyn TypeEnv, elem: Oid, extended: bool) -> Result<HashKind> {
    let base = registry::base_type(env, elem);
    Ok(match base {
        oids::BOOL => HashKind::Bool,
        oids::CHAR => HashKind::Char,
        oids::INT2 => HashKind::Int2,
        oids::INT4 | oids::DATE => HashKind::Int4,
        oids::INT8
        | oids::TIME
        | oids::TIMESTAMP
        | oids::TIMESTAMPTZ
        | oids::PG_LSN
        | oids::XID8 => HashKind::Int8,
        oids::OID
        | oids::XID
        | oids::CID
        | oids::REGPROC
        | oids::REGPROCEDURE
        | oids::REGOPER
        | oids::REGOPERATOR
        | oids::REGCLASS
        | oids::REGTYPE
        | oids::REGROLE
        | oids::REGNAMESPACE
        | oids::REGCOLLATION
        | oids::REGCONFIG
        | oids::REGDICTIONARY => HashKind::Oid,
        oids::TID => HashKind::Tid,
        oids::FLOAT4 => HashKind::Float4,
        oids::FLOAT8 => HashKind::Float8,
        oids::TEXT | oids::VARCHAR => HashKind::Text,
        oids::NAME => HashKind::Name,
        oids::BPCHAR => HashKind::Bpchar,
        oids::BYTEA => HashKind::Bytea,
        oids::UUID => HashKind::Uuid,
        oids::NUMERIC => HashKind::Numeric,
        oids::INTERVAL => HashKind::Interval,
        oids::TIMETZ => HashKind::TimeTz,
        oids::INET | oids::CIDR => HashKind::Inet,
        oids::MACADDR => HashKind::MacAddr,
        oids::MACADDR8 => HashKind::MacAddr8,
        oids::ACLITEM => HashKind::AclItem,
        oids::OIDVECTOR => HashKind::OidVector,
        oids::JSONB => HashKind::Jsonb,
        _ if lacks_hash_opclass(base) => return Err(undefined_hash(env, elem, extended)),
        _ if env.enum_labels(base).is_some() => HashKind::Enum(base),
        _ if env.type_info(base).is_some_and(|t| t.is_range() || t.is_multirange()) => HashKind::Range,
        _ if base == oids::RECORD || env.type_info(base).is_some_and(|t| t.is_composite()) => {
            HashKind::Composite(base)
        }
        // Covers all array types including `int2vector`.
        _ if registry::is_array_type(env, base) => HashKind::Array,
        _ => {
            return Err(PgError::unimplemented(
                "TYP-38",
                format!("hash_array of element type {}", display_name(env, elem)),
            ))
        }
    })
}

fn hash_u32(v: u32, seed: Option<u64>) -> Result<u64> {
    match seed {
        None => Ok(u64::from(compare::pg_hash_uint32(v)?)),
        Some(s) => compare::pg_hash_uint32_extended(v, s),
    }
}

/// `hashint8` / `hashint8extended` fold (also used for timestamps, times, pg_lsn, xid8, interval).
fn fold_int8(v: i64) -> u32 {
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    lo ^ if v >= 0 { hi } else { !hi }
}

fn hash_i64(v: i64, seed: Option<u64>) -> Result<u64> {
    hash_u32(fold_int8(v), seed)
}

fn hash_bytes(b: &[u8], seed: Option<u64>) -> Result<u64> {
    match seed {
        None => Ok(u64::from(compare::pg_hash_bytes(b)?)),
        Some(s) => compare::pg_hash_bytes_extended(b, s),
    }
}

/// `hashfloat8` / `hashfloat4` (and extended): zero hashes to 0 (or seed), NaN is canonicalised.
fn hash_float(v: f64, seed: Option<u64>) -> Result<u64> {
    if v == 0.0 {
        return Ok(seed.unwrap_or(0));
    }
    let key = if v.is_nan() { f64::NAN } else { v };
    hash_bytes(&key.to_ne_bytes(), seed)
}

/// PG 18.7 `hash_aclitem` / `hash_aclitem_extended` (`src/backend/utils/adt/acl.c:769-791`).
fn hash_aclitem(env: &dyn TypeEnv, value: &str, seed: Option<u64>) -> Result<u64> {
    let Some((grantee, privs, grantor)) = extra_types::acl_value_parts(value) else {
        return Err(PgError::internal("malformed aclitem value"));
    };
    let role_oid = |role: &str| -> Result<u32> {
        if role.is_empty() {
            return Ok(0);
        }
        if let Some(rest) = role.strip_prefix(extra_types::ACL_ROLE_OID) {
            return rest.parse::<u32>().map_err(|_| PgError::internal("malformed aclitem role OID"));
        }
        let quoted = format!("\"{}\"", role.replace('"', "\"\""));
        env.reg_lookup(RegKind::Role, &quoted)?
            .ok_or_else(|| PgError::internal(format!("unknown role \"{role}\" in aclitem hash")))
    };
    let grantee_oid = role_oid(grantee)?;
    let grantor_oid = role_oid(grantor)?;
    let mut priv_bits: u32 = 0;
    for &b in privs.as_bytes() {
        if b == b'*' {
            // Grant option bits sit in the upper 32 bits of PG's 64-bit AclMode and truncate out.
            continue;
        }
        let pos = extra_types::ACL_ALL_RIGHTS
            .iter()
            .position(|&r| r == b)
            .ok_or_else(|| PgError::internal("malformed aclitem privilege letter"))?;
        priv_bits |= 1u32 << pos;
    }
    let sum = priv_bits.wrapping_add(grantee_oid).wrapping_add(grantor_oid);
    match seed {
        // PG 18.7 acl.c:790: seed == 0 returns sum directly without mixing.
        None | Some(0) => Ok(u64::from(sum)),
        Some(s) => compare::pg_hash_uint32_extended(sum, s),
    }
}

fn hash_jsonb(ctx: &FuncCtx, d: &Datum, seed: Option<u64>) -> Result<u64> {
    match seed {
        None => match func::call(JSONB_HASH, std::slice::from_ref(d), ctx)? {
            Datum::Int4(h) => Ok(u64::from(h as u32)),
            other => Err(type_mismatch("int4", &other)),
        },
        Some(s) => match func::call(JSONB_HASH_EXTENDED, &[d.clone(), Datum::Int8(s as i64)], ctx)? {
            Datum::Int8(h) => Ok(h as u64),
            other => Err(type_mismatch("int8", &other)),
        },
    }
}

fn require_ctx<'a>(ctx: Option<&'a FuncCtx<'a>>, what: &str) -> Result<&'a FuncCtx<'a>> {
    ctx.ok_or_else(|| PgError::unimplemented("TYP-38", format!("hash of {what} without call context")))
}

fn hash_with_kind(
    env: &dyn TypeEnv,
    ctx: Option<&FuncCtx<'_>>,
    kind: HashKind,
    d: &Datum,
    seed: Option<u64>,
) -> Result<u64> {
    match (kind, d) {
        (HashKind::Bool, Datum::Bool(b)) => hash_u32(u32::from(*b), seed),
        (HashKind::Char, Datum::Char(c)) => hash_u32((*c as i8 as i32) as u32, seed),
        (HashKind::Int2, Datum::Int2(v)) => hash_u32((*v as i32) as u32, seed),
        (HashKind::Int4, Datum::Int4(v)) | (HashKind::Int4, Datum::Date(v)) => hash_u32(*v as u32, seed),
        (HashKind::Int8, Datum::Int8(v))
        | (HashKind::Int8, Datum::Time(v))
        | (HashKind::Int8, Datum::Timestamp(v))
        | (HashKind::Int8, Datum::TimestampTz(v)) => hash_i64(*v, seed),
        (HashKind::Oid, Datum::Oid(v)) => hash_u32(*v, seed),
        (HashKind::Tid, Datum::Int8(_)) => hash_bytes(&tid::hash_image(d)?, seed),
        (HashKind::Float4, Datum::Float4(f)) => hash_float(f64::from(*f), seed),
        (HashKind::Float8, Datum::Float8(f)) => hash_float(*f, seed),
        (HashKind::Text, Datum::Text(s)) => hash_bytes(&collate::hash_input(env, s)?, seed),
        // PG `hashname` always hashes stored server bytes without collation sort keys.
        (HashKind::Name, Datum::Text(s)) => {
            hash_bytes(&encoding::server_bytes(env.database_text().encoding, s), seed)
        }
        (HashKind::Bpchar, Datum::Text(s)) => {
            hash_bytes(&collate::hash_input(env, s.trim_end_matches(' '))?, seed)
        }
        (HashKind::Bytea, Datum::Bytea(b)) => hash_bytes(b, seed),
        (HashKind::Uuid, Datum::Uuid(u)) => hash_bytes(u, seed),
        (HashKind::Numeric, Datum::Numeric(n)) => numeric::funcs::hash_value(n, seed),
        (HashKind::Interval, Datum::Interval(iv)) => hash_i64(datetime::interval::hash_input(iv), seed),
        (HashKind::TimeTz, Datum::TimeTz(t, z)) => Ok(hash_i64(*t, seed)? ^ hash_u32(*z as u32, seed)?),
        (HashKind::Inet, Datum::Inet(v)) => hash_bytes(&network::inet_hash_bytes(v), seed),
        (HashKind::MacAddr, Datum::MacAddr(b)) => hash_bytes(b, seed),
        (HashKind::MacAddr8, Datum::MacAddr8(b)) => hash_bytes(b, seed),
        (HashKind::AclItem, Datum::Text(s)) => hash_aclitem(env, s, seed),
        (HashKind::OidVector, Datum::Array(a)) => hash_bytes(&scalar::oid_types::oidvector_bytes(a)?, seed),
        (HashKind::Jsonb, Datum::Jsonb(_)) => hash_jsonb(require_ctx(ctx, "jsonb")?, d, seed),
        (HashKind::Enum(ty), Datum::Text(s)) => hash_u32(enum_type::label_oid(env, ty, s)?, seed),
        (HashKind::Range, d) => range::funcs::hash(env, d, seed),
        (HashKind::Array, Datum::Array(a)) => match ctx {
            Some(c) => hash_array_value_ctx(c, a, seed),
            None => crate::array::funcs::hash_array_value(env, a, seed),
        },
        (HashKind::Composite(ty), Datum::Record(vals)) => {
            record::hash_record_value(require_ctx(ctx, "composite")?, TypeId::of(ty), vals, seed)
        }
        (_, other) => Err(type_mismatch("hashable value", other)),
    }
}

/// PostgreSQL's default hash of one non-NULL value using only a `TypeEnv` (32-bit, or 64-bit seeded).
pub(crate) fn hash_element_env(env: &dyn TypeEnv, ty: Oid, d: &Datum, seed: Option<u64>) -> Result<u64> {
    let kind = hash_kind(env, ty, seed.is_some())?;
    hash_with_kind(env, None, kind, d, seed)
}

/// PostgreSQL's default hash of one non-NULL record field with full `FuncCtx` support (covers `jsonb`,
/// nested composites, `record` array element error wrapping, and `oidvector` / `int2vector`).
pub(crate) fn hash_element_ctx(ctx: &FuncCtx<'_>, ty: Oid, d: &Datum, seed: Option<u64>) -> Result<u64> {
    if let Datum::Record(vals) = d {
        return record::hash_record_value(ctx, TypeId::of(registry::base_type(ctx.env, ty)), vals, seed);
    }
    if let Datum::Array(a) = d {
        if registry::base_type(ctx.env, ty) == oids::OIDVECTOR {
            return hash_bytes(&scalar::oid_types::oidvector_bytes(a)?, seed);
        }
        let unhashable = || {
            PgError::new(
                SqlState::UNDEFINED_FUNCTION,
                missing_hash_function(&format!("{}[]", display_name(ctx.env, a.elem)), seed.is_some()),
            )
        };
        if a.elem == oids::RECORD {
            return Err(unhashable());
        }
        return hash_array_value_ctx(ctx, a, seed).map_err(|e| {
            if e.sqlstate == SqlState::UNDEFINED_FUNCTION {
                unhashable()
            } else {
                e
            }
        });
    }
    let kind = hash_kind(ctx.env, ty, seed.is_some())?;
    hash_with_kind(ctx.env, Some(ctx), kind, d, seed)
}

fn hash_array_value_inner(
    env: &dyn TypeEnv,
    ctx: Option<&FuncCtx<'_>>,
    a: &Array,
    seed: Option<u64>,
) -> Result<u64> {
    let kind = hash_kind(env, a.elem, seed.is_some())?;
    let mut result: u64 = 1;
    for item in &a.items {
        let h = if item.is_null() { 0 } else { hash_with_kind(env, ctx, kind, item, seed)? };
        result = (result << 5).wrapping_sub(result).wrapping_add(h);
    }
    // Without a seed PG accumulates in uint32; the low half of the 64-bit fold is that value.
    Ok(if seed.is_some() { result } else { result & u64::from(u32::MAX) })
}

/// `hash_array` / `hash_array_extended` body using only a `TypeEnv`.
pub(crate) fn hash_array_value_env(env: &dyn TypeEnv, a: &Array, seed: Option<u64>) -> Result<u64> {
    hash_array_value_inner(env, None, a, seed)
}

/// `hash_array` / `hash_array_extended` body with full `FuncCtx` support.
pub(crate) fn hash_array_value_ctx(ctx: &FuncCtx<'_>, a: &Array, seed: Option<u64>) -> Result<u64> {
    hash_array_value_inner(ctx.env, Some(ctx), a, seed)
}

#[cfg(test)]
#[path = "hash_builtin_tests.rs"]
mod tests;
