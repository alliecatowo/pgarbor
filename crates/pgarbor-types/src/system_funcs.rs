//! Type-system / information functions that need no catalog beyond `TypeEnv` (TYPE-12). Lease TYP-43.
//!
//! PG18 reference: `utils/adt/misc.c` (`pg_typeof`, `pg_num_nulls`, `pg_column_size`?), `format_type.c`,
//! `version.c` (`pgsql_version`), `mbutils.c` (encodings), `dbsize.c` (`pg_size_pretty`, `pg_size_bytes`),
//! `regproc.c` (`to_regtype`, `to_regtypemod`), `src/backend/catalog/information_schema.sql`
//! (`_pg_char_max_length` etc.).
//! Owned procs (ImplModule::System):
//! - `pg_typeof(any)` → regtype `Datum::Oid(ctx.arg_types[0].oid)`; `format_type(oid, int4)` →
//!   `names::format_type` (NULL oid → NULL; unknown oid → `???`); `oidvectortypes`; `pg_basetype`.
//! - `pgsql_version` (`version()`): exactly `PostgreSQL 18.7 (PGArbor <CARGO_PKG_VERSION>) on
//!   <std::env::consts::ARCH>-<std::env::consts::OS>, compiled by rustc, 64-bit`. Tools only parse the
//!   leading `PostgreSQL 18.6`; this is a documented, intentional difference from the oracle
//!   (`PostgreSQL 18.7 (Debian 18.7-1.pgdg13+5) on x86_64-pc-linux-gnu, compiled by gcc ...`).
//!   The `server_version` GUC is owned by the pgarbor crate.
//! - `pg_num_nulls`, `pg_num_nonnulls` (VARIADIC "any"); `pg_column_size(any)` (size of the
//!   `tuple::encode_value` encoding — documented divergence from PG's varlena sizes);
//!   `pg_column_compression` → NULL.
//! - Encodings: `getdatabaseencoding`, `pg_client_encoding` → `UTF8`; `PG_encoding_to_char(6)` → `UTF8`
//!   (encoding ids per PG `pg_enc`: 0 SQL_ASCII, 6 UTF8, 8 LATIN1 ...); `PG_char_to_encoding`;
//!   `pg_encoding_max_length_sql`.
//! - `pg_size_pretty(int8|numeric)` (`10 kB`, `1024 bytes`, rounding half-up per PG18 `pg_size_pretty`),
//!   `pg_size_bytes(text)` (errors 22023 `invalid size: "x"`).
//! - `to_regtype(text)`, `to_regtypemod(text)` (NULL when not found; uses `names::parse_type_string`).
//! - `timeofday()` → text like `Thu Feb 29 13:01:02.500000 2024 UTC` from `ctx.session.clock_timestamp()`.
//! - `parse_ident(text, strict bool)`, `unicode_version` (`16.0`), `icu_unicode_version` (NULL),
//!   `pg_collation_for(any)` (`"default"` for collatable types, NULL otherwise), `pg_settings_get_flags` (`guc_flags`).
//! - SQL-language information_schema helpers, matched by OID (pure functions of (typid, typmod)):
//!   `_pg_char_max_length` (13298), `_pg_char_octet_length` (13299), `_pg_numeric_precision` (13301),
//!   `_pg_numeric_precision_radix` (13302), `_pg_numeric_scale` (13303), `_pg_datetime_precision` (13304),
//!   `_pg_interval_type` (13305) — port their SQL bodies from `information_schema.sql` (they follow
//!   domains via `_pg_truetypid` — callers pass the true type already).
#[path = "system_funcs_format.rs"]
mod format;
#[path = "system_funcs_info.rs"]
mod info;

pub(crate) use info::ENCODINGS;
pub use info::encoding_id;

use crate::array::Array;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, RegKind};
use crate::datum::{type_mismatch, Datum};
use crate::func::FuncImpl;
use crate::names;
use crate::numeric::Numeric;
use crate::oids;
use crate::scalar::oid_types::reg_numeric_input;
use crate::tuple;
use format::{parse_ident_sql, size_bytes_sql, size_pretty_int8_sql, size_pretty_numeric_sql, timeofday_sql};
use info::{
    char_max_length_sql, char_octet_length_sql, char_to_encoding_sql, client_encoding_sql,
    database_encoding_sql, datetime_precision_sql, encoding_max_length_sql, encoding_to_char_sql,
    interval_type_sql, numeric_precision_radix_sql, numeric_precision_sql, numeric_scale_sql,
};
use pgarbor_common::{Oid, PgError, Result, SqlState};

const LEASE: &str = "TYP-43";

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    if proc.lang == 14 {
        // SQL-language builtins have an empty prosrc: match by OID.
        return match proc.oid {
            13298 => Some(FuncImpl::Scalar(char_max_length_sql)),
            13299 => Some(FuncImpl::Scalar(char_octet_length_sql)),
            13301 => Some(FuncImpl::Scalar(numeric_precision_sql)),
            13302 => Some(FuncImpl::Scalar(numeric_precision_radix_sql)),
            13303 => Some(FuncImpl::Scalar(numeric_scale_sql)),
            13304 => Some(FuncImpl::Scalar(datetime_precision_sql)),
            13305 => Some(FuncImpl::Scalar(interval_type_sql)),
            _ => None,
        };
    }
    match proc.prosrc {
        "pgsql_version" => Some(FuncImpl::Scalar(version_sql)),
        "timeofday" => Some(FuncImpl::Scalar(timeofday_sql)),
        "pg_num_nulls" => Some(FuncImpl::Scalar(num_nulls_sql)),
        "pg_num_nonnulls" => Some(FuncImpl::Scalar(num_nonnulls_sql)),
        "pg_client_encoding" => Some(FuncImpl::Scalar(client_encoding_sql)),
        "getdatabaseencoding" => Some(FuncImpl::Scalar(database_encoding_sql)),
        "format_type" => Some(FuncImpl::Scalar(format_type_sql)),
        "PG_char_to_encoding" => Some(FuncImpl::Scalar(char_to_encoding_sql)),
        "parse_ident" => Some(FuncImpl::Scalar(parse_ident_sql)),
        "pg_column_size" => Some(FuncImpl::Scalar(column_size_sql)),
        "oidvectortypes" => Some(FuncImpl::Scalar(oidvectortypes_sql)),
        "PG_encoding_to_char" => Some(FuncImpl::Scalar(encoding_to_char_sql)),
        "pg_typeof" => Some(FuncImpl::Scalar(pg_typeof_sql)),
        "pg_column_compression" => Some(FuncImpl::Scalar(column_compression_sql)),
        // Only a column of a stored row has a chunk identifier; the executor answers for one.
        "pg_column_toast_chunk_id" => Some(FuncImpl::Scalar(column_compression_sql)),
        "pg_size_pretty" => Some(FuncImpl::Scalar(size_pretty_int8_sql)),
        "pg_size_pretty_numeric" => Some(FuncImpl::Scalar(size_pretty_numeric_sql)),
        "pg_encoding_max_length_sql" => Some(FuncImpl::Scalar(encoding_max_length_sql)),
        "pg_collation_for" => Some(FuncImpl::Scalar(collation_for_sql)),
        "pg_size_bytes" => Some(FuncImpl::Scalar(size_bytes_sql)),
        "to_regtype" => Some(FuncImpl::Scalar(to_regtype_sql)),
        "to_regtypemod" => Some(FuncImpl::Scalar(to_regtypemod_sql)),
        "unicode_version" => Some(FuncImpl::Scalar(unicode_version_sql)),
        "icu_unicode_version" => Some(FuncImpl::Scalar(icu_unicode_version_sql)),
        "pg_settings_get_flags" => Some(FuncImpl::Scalar(settings_get_flags_sql)),
        "pg_basetype" => Some(FuncImpl::Scalar(basetype_sql)),
        _ => None,
    }
}

/// 0A000 for a System-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented(LEASE, format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument helpers. Strict procs receive non-NULL arguments; the non-strict ones check for NULL.
// ---------------------------------------------------------------------------------------------

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal(format!("missing function argument {}", i + 1)))
}

fn oid_at(args: &[Datum], i: usize) -> Result<Oid> {
    match arg(args, i)? {
        Datum::Oid(v) => Ok(*v),
        other => Err(type_mismatch("oid", other)),
    }
}

fn int4_at(args: &[Datum], i: usize) -> Result<i32> {
    match arg(args, i)? {
        Datum::Int4(v) => Ok(*v),
        other => Err(type_mismatch("int4", other)),
    }
}

fn int8_at(args: &[Datum], i: usize) -> Result<i64> {
    match arg(args, i)? {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("int8", other)),
    }
}

fn bool_at(args: &[Datum], i: usize) -> Result<bool> {
    match arg(args, i)? {
        Datum::Bool(v) => Ok(*v),
        other => Err(type_mismatch("bool", other)),
    }
}

fn text_at(args: &[Datum], i: usize) -> Result<&str> {
    match arg(args, i)? {
        Datum::Text(s) => Ok(s.as_str()),
        other => Err(type_mismatch("text", other)),
    }
}

fn numeric_at(args: &[Datum], i: usize) -> Result<&Numeric> {
    match arg(args, i)? {
        Datum::Numeric(n) => Ok(n),
        other => Err(type_mismatch("numeric", other)),
    }
}

fn int4_or_null(v: Option<i32>) -> Datum {
    match v {
        Some(x) => Datum::Int4(x),
        None => Datum::Null,
    }
}

// ---------------------------------------------------------------------------------------------
// version / pg_typeof / format_type / oidvectortypes / pg_basetype
// ---------------------------------------------------------------------------------------------

/// `version()`.
fn version_sql(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(format!(
        "PostgreSQL {} (PGArbor {}) on {}-{}, compiled by rustc, 64-bit",
        pgarbor_common::PG_VERSION,
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        std::env::consts::OS
    )))
}

/// `pg_typeof(any)`: the declared-at-call type of the argument, as regtype.
fn pg_typeof_sql(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Oid(ctx.arg_type(0).oid))
}

/// `format_type(oid, int4)` — not strict: a NULL OID gives NULL, a NULL typmod means no typmod.
fn format_type_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let oid = match arg(args, 0)? {
        Datum::Null => return Ok(Datum::Null),
        Datum::Oid(v) => *v,
        other => return Err(type_mismatch("oid", other)),
    };
    Ok(Datum::Text(match args.get(1) {
        None | Some(Datum::Null) => names::display_name(ctx.env, oid),
        Some(Datum::Int4(t)) => names::format_type(ctx.env, oid, *t)?,
        Some(other) => return Err(type_mismatch("int4", other)),
    }))
}

/// `oidvectortypes(oidvector)`: comma-separated `format_type` names with no typmod.
fn oidvectortypes_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let items = match arg(args, 0)? {
        Datum::Array(a) => &a.items,
        other => return Err(type_mismatch("oidvector", other)),
    };
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        let oid = match item {
            Datum::Oid(v) => *v,
            other => return Err(type_mismatch("oid", other)),
        };
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&names::format_type(ctx.env, oid, -1)?);
    }
    Ok(Datum::Text(out))
}

/// `pg_basetype(regtype)`: follow domains to the bottom base type; NULL for an unknown OID.
fn basetype_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    // A domain cycle cannot exist in a consistent catalog; bound the walk anyway.
    const MAX_DOMAIN_DEPTH: usize = 1024;
    let mut oid = oid_at(args, 0)?;
    for _ in 0..MAX_DOMAIN_DEPTH {
        let Some(info) = ctx.env.type_info(oid) else {
            return Ok(Datum::Null);
        };
        if !info.is_domain() {
            return Ok(Datum::Oid(oid));
        }
        oid = info.basetype;
    }
    Err(PgError::corruption(format!("domain chain of type {oid} is too deep")))
}

// ---------------------------------------------------------------------------------------------
// num_nulls / num_nonnulls / column_size / column_compression / collation_for
// ---------------------------------------------------------------------------------------------

/// `num_nulls(VARIADIC "any")`: the arguments arrive individually (see module docs).
fn num_nulls_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let nulls = args.iter().filter(|a| a.is_null()).count();
    Ok(Datum::Int4(nulls as i32))
}

/// `num_nonnulls(VARIADIC "any")`.
fn num_nonnulls_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let nonnulls = args.iter().filter(|a| !a.is_null()).count();
    Ok(Datum::Int4(nonnulls as i32))
}

/// `pg_column_size(any)`: fixed-length types report their `typlen` (PostgreSQL `datumGetSize`),
/// text and bytea their varlena size; everything else is the byte length of the row-tuple encoding of
/// the value (documented divergence).
fn column_size_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let value = arg(args, 0)?;
    // Geometric values report PostgreSQL's documented sizes.
    if let Datum::Geo(geo) = value {
        return Ok(Datum::Int4(geo.datum_size() as i32));
    }
    if let Some(len) = ctx.env.type_info(ctx.arg_type(0).oid).map(|t| t.len).filter(|len| *len > 0) {
        return Ok(Datum::Int4(i32::from(len)));
    }
    // Computed values have the full varlena header. The executor recognizes stored arguments.
    let varlena = |data_len: usize| Ok(Datum::Int4((data_len + 4) as i32));
    match value {
        Datum::Text(text) => return varlena(ctx.server_bytes(text).len()),
        Datum::Bytea(bytes) => return varlena(bytes.len()),
        Datum::Record(fields) => return Ok(Datum::Int4(record_column_size(ctx, ctx.arg_type(0), fields)? as i32)),
        _ => {}
    }
    let mut buf = Vec::new();
    tuple::encode_value(value, &mut buf)?;
    Ok(Datum::Int4(buf.len() as i32))
}

/// PG `heap_compute_data_size_ext` + `HeapTupleHeader` size (`t_hoff`): computes the physical
/// byte size of a composite or anonymous `record` datum.
fn record_column_size(ctx: &FuncCtx, ty: crate::TypeId, fields: &[Datum]) -> Result<usize> {
    const TUPLE_HEADER_BASE: usize = 23; // offsetof(HeapTupleHeaderData, t_bits)
    const MAX_SHORT_DATA: usize = 126; // VARATT_CAN_MAKE_SHORT limit
    let bitmap = if fields.iter().any(Datum::is_null) { fields.len().div_ceil(8) } else { 0 };
    let header = crate::physical::max_align(TUPLE_HEADER_BASE + bitmap);

    // Resolve field types from composite descriptor, anonymous record descriptor, or runtime values.
    let mut base = ty.oid;
    while let Some(info) = ctx.env.type_info(base).filter(|i| i.basetype != 0) {
        base = info.basetype;
    }
    let declared: Option<Vec<crate::TypeId>> = if base == oids::RECORD {
        crate::anon_record::field_types(ctx.env, ty).map(|ts| ts.to_vec())
    } else {
        ctx.env.composite_fields(base).map(|fs| fs.iter().map(|f| f.type_id).collect())
    };

    let mut data_len = 0usize;
    for (i, field) in fields.iter().enumerate() {
        if field.is_null() {
            continue;
        }
        let fty = declared
            .as_ref()
            .and_then(|ts| ts.get(i).copied())
            .filter(|t| t.oid != oids::UNKNOWN)
            .unwrap_or_else(|| crate::anon_record::infer_field_type(ctx.env, field));
        let info = ctx.env.type_info(fty.oid);
        let align = match info.as_ref().map(|t| t.align).unwrap_or(b'i') {
            b'c' => 1,
            b's' => 2,
            b'd' => 8,
            _ => 4,
        };
        let storage = info.as_ref().map(|t| t.storage).unwrap_or(b'x');
        let (size, packed) = match field {
            Datum::Record(inner) => {
                let total = record_column_size(ctx, fty, inner)?;
                let payload = total.saturating_sub(4);
                if payload <= MAX_SHORT_DATA && storage != b'p' {
                    (1 + payload, true)
                } else {
                    (total, false)
                }
            }
            Datum::Text(text) if info.as_ref().is_none_or(|t| t.len == -1) => {
                let payload = ctx.server_bytes(text).len();
                if payload <= MAX_SHORT_DATA && storage != b'p' {
                    (1 + payload, true)
                } else {
                    (4 + payload, false)
                }
            }
            Datum::Bytea(bytes) if info.as_ref().is_none_or(|t| t.len == -1) => {
                let payload = bytes.len();
                if payload <= MAX_SHORT_DATA && storage != b'p' {
                    (1 + payload, true)
                } else {
                    (4 + payload, false)
                }
            }
            Datum::Geo(geo) if info.as_ref().is_none_or(|t| t.len > 0) => (geo.datum_size(), false),
            _ => match crate::physical::stored_size(ctx.env, fty.oid, field) {
                Ok(s) => {
                    let is_varlena = info.as_ref().is_some_and(|t| t.len == -1);
                    let packed = is_varlena && s <= MAX_SHORT_DATA + 1 && storage != b'p';
                    (s, packed)
                }
                Err(_) => { // Fallback matching column_size_sql when type metadata is missing or mismatched.
                    let mut buf = Vec::new();
                    tuple::encode_value(field, &mut buf)?;
                    (buf.len(), false)
                }
            },
        };
        data_len = if packed { data_len } else { crate::physical::align_up(data_len, align) } + size;
    }
    Ok(header + data_len)
}

/// `pg_column_compression(any)`: PGArbor never compresses values out of line, so NULL.
fn column_compression_sql(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Null)
}

/// PG `pg_collation_for`: the collation of the argument, which the call carries as its input collation
/// (`PG_GET_COLLATION`). No collation (0, or indeterminate) gives NULL.
fn collation_for_sql(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    // PG raises this when the call runs, so a view or an empty scan over `COLLATION FOR (1)` succeeds.
    let Some(arg) = ctx.arg_types.first() else { return Ok(Datum::Null) };
    let collatable = arg.oid == oids::UNKNOWN || ctx.env.type_info(arg.oid).is_some_and(|t| t.is_collatable());
    if !collatable {
        let shown = names::format_type(ctx.env, arg.oid, -1)?;
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("collations are not supported by type {shown}")));
    }
    if ctx.collation == 0 || ctx.collation == oids::INDETERMINATE_COLLATION {
        return Ok(Datum::Null);
    }
    match ctx.env.collation_name(ctx.collation) {
        Some(name) => Ok(Datum::Text(name)),
        None => Err(PgError::internal(format!("cache lookup failed for collation {}", ctx.collation))),
    }
}

// ---------------------------------------------------------------------------------------------
// to_regtype / to_regtypemod
// ---------------------------------------------------------------------------------------------

/// Errors PostgreSQL reports softly while reading a type name; a syntax error from the grammar is not one.
fn is_soft_type_name_error(e: &PgError) -> bool {
    e.sqlstate == SqlState::UNDEFINED_OBJECT
        || e.sqlstate == SqlState::INVALID_SCHEMA_NAME
        || (e.sqlstate == SqlState::SYNTAX_ERROR && e.message.starts_with("invalid type name"))
}

/// `to_regtype(text)`: NULL when the type does not exist (42704), other errors propagate.
fn to_regtype_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let text = text_at(args, 0)?;
    if let Some(oid) = reg_numeric_input(RegKind::Type, text) {
        // A number out of range is a soft error.
        return Ok(oid.map_or(Datum::Null, Datum::Oid));
    }
    if names::is_no_type_string(text) {
        return Ok(Datum::Null);
    }
    match names::parse_type_string(ctx.env, text) {
        Ok(tid) => Ok(Datum::Oid(tid.oid)),
        Err(e) if is_soft_type_name_error(&e) => Ok(Datum::Null),
        Err(e) => Err(e),
    }
}

/// `to_regtypemod(text)`: the typmod of the parsed type name, NULL when the type does not exist.
fn to_regtypemod_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let text = text_at(args, 0)?;
    if names::is_no_type_string(text) {
        return Ok(Datum::Null);
    }
    match names::parse_type_string(ctx.env, text) {
        Ok(tid) => Ok(Datum::Int4(tid.typmod)),
        Err(e) if is_soft_type_name_error(&e) => Ok(Datum::Null),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------------------------
// Unicode / settings
// ---------------------------------------------------------------------------------------------

fn unicode_version_sql(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text("16.0".to_string()))
}

/// PGArbor is not built against ICU, so PG's `icu_unicode_version()` is NULL.
fn icu_unicode_version_sql(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Null)
}

/// `pg_settings_get_flags(text)`: NULL for a name that is no parameter.
fn settings_get_flags_sql(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let Some(Datum::Text(name)) = args.first() else { return Ok(Datum::Null) };
    Ok(match crate::guc_flags::flags(name) {
        Some(flags) => Datum::array(Array::from_vec(oids::TEXT, flags.iter().map(|f| Datum::Text((*f).to_string())).collect())),
        None => Datum::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::format::parse_ident_parts;
    use super::*;
    use crate::context::{IoConfig, TestSession};
    use crate::datum::TypeId;
    use crate::func::ScalarFn;
    use crate::numeric::io as numeric_io;
    use crate::registry::builtin_env;

    /// Run `f` with a call context over the builtin catalog, pinned GUCs and a fixed clock (0).
    fn with_ctx<R>(tys: &[TypeId], f: impl FnOnce(&FuncCtx<'_>) -> R) -> R {
        let io = IoConfig::default();
        let sess = TestSession::default();
        let ctx = FuncCtx {
            env: builtin_env(),
            io: &io,
            session: &sess,
            arg_types: tys,
            result_type: TypeId::TEXT,
            collation: 0,
        };
        f(&ctx)
    }

    fn text(s: &str) -> Datum {
        Datum::Text(s.to_string())
    }

    #[test]
    fn pg_typeof_reports_argument_type() {
        let r = with_ctx(&[TypeId::INT4], |c| pg_typeof_sql(&[Datum::Int4(1)], c));
        assert_eq!(r.expect("ok"), Datum::Oid(23));
    }

    #[test]
    fn format_type_acceptance() {
        let r = with_ctx(&[], |c| format_type_sql(&[Datum::Oid(1043), Datum::Int4(14)], c));
        assert_eq!(r.expect("ok"), text("character varying(10)"));
        let r = with_ctx(&[], |c| format_type_sql(&[Datum::Null, Datum::Int4(14)], c));
        assert_eq!(r.expect("ok"), Datum::Null);
        // NULL typmod leaves FORMAT_TYPE_TYPEMOD_GIVEN unset (bpchar prints as "character"); -1 sets it.
        let r = with_ctx(&[], |c| format_type_sql(&[Datum::Oid(1042), Datum::Null], c));
        assert_eq!(r.expect("ok"), text("character"));
        let r = with_ctx(&[], |c| format_type_sql(&[Datum::Oid(1042), Datum::Int4(-1)], c));
        assert_eq!(r.expect("ok"), text("bpchar"));
    }

    #[test]
    fn version_prefix() {
        let r = with_ctx(&[], |c| version_sql(&[], c)).expect("ok");
        let s = r.as_str().unwrap_or_default();
        assert!(s.starts_with("PostgreSQL 18.7 (PGArbor"), "{s}");
    }

    #[test]
    fn size_pretty_int8_matches_pg() {
        let pretty = |v: i64| with_ctx(&[], |c| size_pretty_int8_sql(&[Datum::Int8(v)], c)).expect("ok");
        assert_eq!(pretty(10240), text("10 kB"));
        assert_eq!(pretty(1024), text("1024 bytes"));
        assert_eq!(pretty(-10240), text("-10 kB"));
        assert_eq!(pretty(1_048_576), text("1024 kB"));
        assert_eq!(pretty(20 * 1024 * 1024), text("20 MB"));
    }

    #[test]
    fn size_pretty_numeric_keeps_display_scale() {
        let n = numeric_io::parse_numeric("1.50").expect("numeric");
        let r = with_ctx(&[], |c| size_pretty_numeric_sql(&[Datum::Numeric(n)], c));
        assert_eq!(r.expect("ok"), text("1.50 bytes"));
    }

    #[test]
    fn size_bytes_parses_units() {
        let parse = |s: &str| with_ctx(&[], |c| size_bytes_sql(&[text(s)], c));
        assert_eq!(parse("1 MB").expect("ok"), Datum::Int8(1_048_576));
        assert_eq!(parse("  2kB ").expect("ok"), Datum::Int8(2048));
        assert_eq!(parse("3 B").expect("ok"), Datum::Int8(3));
        assert_eq!(parse("1.5e3").expect("ok"), Datum::Int8(1500));
        let e = parse("x").expect_err("invalid");
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "invalid size: \"x\"");
        let e = parse("1 furlong").expect_err("bad unit");
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }

    #[test]
    fn encodings() {
        assert_eq!(with_ctx(&[], |c| database_encoding_sql(&[], c)).expect("ok"), text("UTF8"));
        assert_eq!(with_ctx(&[], |c| client_encoding_sql(&[], c)).expect("ok"), text("UTF8"));
        assert_eq!(
            with_ctx(&[], |c| encoding_to_char_sql(&[Datum::Int4(6)], c)).expect("ok"),
            text("UTF8")
        );
        assert_eq!(
            with_ctx(&[], |c| char_to_encoding_sql(&[text("UTF-8")], c)).expect("ok"),
            Datum::Int4(6)
        );
        assert_eq!(
            with_ctx(&[], |c| char_to_encoding_sql(&[text("nosuch")], c)).expect("ok"),
            Datum::Int4(-1)
        );
        assert_eq!(
            with_ctx(&[], |c| encoding_max_length_sql(&[Datum::Int4(6)], c)).expect("ok"),
            Datum::Int4(4)
        );
        assert_eq!(
            with_ctx(&[], |c| encoding_max_length_sql(&[Datum::Int4(99)], c)).expect("ok"),
            Datum::Null
        );
    }

    #[test]
    fn information_schema_helpers() {
        let call = |f: ScalarFn, a: &[Datum]| with_ctx(&[], |c| f(a, c)).expect("ok");
        assert_eq!(call(char_max_length_sql, &[Datum::Oid(1043), Datum::Int4(14)]), Datum::Int4(10));
        assert_eq!(call(char_octet_length_sql, &[Datum::Oid(1043), Datum::Int4(14)]), Datum::Int4(40));
        assert_eq!(call(numeric_precision_sql, &[Datum::Oid(23), Datum::Int4(-1)]), Datum::Int4(32));
        assert_eq!(call(numeric_precision_radix_sql, &[Datum::Oid(1700), Datum::Int4(-1)]), Datum::Int4(10));
        assert_eq!(
            call(numeric_precision_sql, &[Datum::Oid(1700), Datum::Int4(((10 << 16) | 2) + 4)]),
            Datum::Int4(10)
        );
        assert_eq!(call(numeric_scale_sql, &[Datum::Oid(1700), Datum::Int4(((10 << 16) | 2) + 4)]), Datum::Int4(2));
        assert_eq!(call(datetime_precision_sql, &[Datum::Oid(1082), Datum::Int4(-1)]), Datum::Int4(0));
        assert_eq!(call(datetime_precision_sql, &[Datum::Oid(1184), Datum::Int4(-1)]), Datum::Int4(6));
        assert_eq!(call(char_max_length_sql, &[Datum::Oid(1043), Datum::Int4(-1)]), Datum::Null);
    }

    #[test]
    fn to_regtype_and_typmod() {
        assert_eq!(with_ctx(&[], |c| to_regtype_sql(&[text("nosuch")], c)).expect("ok"), Datum::Null);
        assert_eq!(with_ctx(&[], |c| to_regtype_sql(&[text("integer")], c)).expect("ok"), Datum::Oid(23));
        assert_eq!(
            with_ctx(&[], |c| to_regtypemod_sql(&[text("varchar(10)")], c)).expect("ok"),
            Datum::Int4(14)
        );
        assert_eq!(with_ctx(&[], |c| to_regtypemod_sql(&[text("nosuch")], c)).expect("ok"), Datum::Null);
    }

    #[test]
    fn timeofday_format() {
        assert_eq!(
            with_ctx(&[], |c| timeofday_sql(&[], c)).expect("ok"),
            text("Sat Jan 01 00:00:00.000000 2000 UTC")
        );
    }

    #[test]
    fn parse_ident_cases() {
        assert_eq!(parse_ident_parts("\"Foo\".Bar ", false).expect("ok"), vec!["Foo".to_string(), "bar".to_string()]);
        assert_eq!(parse_ident_parts("\"a\"\"b\"", true).expect("ok"), vec!["a\"b".to_string()]);
        assert_eq!(parse_ident_parts("abc junk", false).expect("ok"), vec!["abc".to_string()]);
        let e = parse_ident_parts("abc junk", true).expect_err("strict");
        assert_eq!(e.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(e.message, "string is not a valid identifier: \"abc junk\"");
        assert!(parse_ident_parts("", false).is_err());
        let e = parse_ident_parts("\"open", false).expect_err("unclosed");
        assert_eq!(e.detail.as_deref(), Some("String has unclosed double quotes."));
    }

    #[test]
    fn unicode_and_settings() {
        assert_eq!(with_ctx(&[], |c| unicode_version_sql(&[], c)).expect("ok"), text("16.0"));
        assert_eq!(with_ctx(&[], |c| icu_unicode_version_sql(&[], c)).expect("ok"), Datum::Null);
    }

    #[test]
    fn num_nulls_counts_arguments() {
        let args = [Datum::Int4(1), Datum::Null, Datum::Null];
        assert_eq!(with_ctx(&[], |c| num_nulls_sql(&args, c)).expect("ok"), Datum::Int4(2));
        assert_eq!(with_ctx(&[], |c| num_nonnulls_sql(&args, c)).expect("ok"), Datum::Int4(1));
    }

    #[test]
    fn oidvectortypes_joins_names() {
        let arr = Array::from_vec(oids::OID, vec![Datum::Oid(23), Datum::Oid(1043)]);
        let r = with_ctx(&[], |c| oidvectortypes_sql(&[Datum::array(arr)], c));
        assert_eq!(r.expect("ok"), text("integer, character varying"));
    }
}
