//! SQL type names -> `TypeId` (SQL-07). PG references: `parse_type.c` (`typenameTypeId`,
//! `typenameTypeIdAndMod`, `LookupTypeName`), `gram.y` `Typename`/`SimpleTypename`/`GenericType`/
//! `Numeric`/`Character`/`ConstDatetime`/`ConstInterval`, `format_type.c`.
//!
//! The heavy lifting is `pgarbor_types::names::resolve_type_name(env, &TypeName)`; this module only
//! converts `sqlparser::ast::DataType` / `ObjectName` into [`pgarbor_types::names::TypeName`]:
//!
//! | sqlparser `DataType` | `TypeName.name` (lower-case, single spaces) | typmods |
//! |---|---|---|
//! | `Int(None)`/`Integer(None)`/`Int4` | `integer` / `int4` as written | - |
//! | `SmallInt`/`Int2`, `BigInt`/`Int8`, `Real`/`Float4`, `DoublePrecision`/`Float8`/`Double`, `Float(None)` | `smallint`, `bigint`, `real`, `double precision`, `double precision` | - |
//! | `Float(Some(p))` | PG: p<=24 -> `real`, 25..=53 -> `double precision`, else 22023 `precision for type float must be less than 54 bits`, p<1 -> `precision for type float must be at least 1 bit` | - |
//! | `Numeric(info)`/`Decimal(info)`/`Dec` | `numeric` | `[p]` or `[p, s]` from `ExactNumberInfo` |
//! | `Varchar(len)`/`CharVarying`/`CharacterVarying` | `character varying` | `[n]` (`CharacterLength::IntegerLength`); `MAX` is not PG -> 42601 |
//! | `Char`/`Character`/`Nchar` (no length) | `character` (bpchar, length 1) | `[n]` |
//! | `Text`, `String`? | `text` | - |
//! | `Boolean`/`Bool` | `boolean` | - |
//! | `Date`, `Time(prec, tz)`, `Timestamp(prec, tz)`, `Datetime`? | `date`, `time without time zone` / `time with time zone`, `timestamp without time zone` / `timestamp with time zone` (`TimezoneInfo::{None,WithoutTimeZone,Tz,WithTimeZone}`) | `[prec]` |
//! | `Interval { fields, precision }` | `interval` | `interval_range` from `fields` (YEAR, MONTH, DAY, HOUR, MINUTE, SECOND, YEAR TO MONTH, DAY TO HOUR, ... as the `datetime::interval_fields` bits) and `[precision]` |
//! | `Bytea`, `Uuid`, `JSON`, `JSONB`, `Regclass`, `Oid`? | `bytea`, `uuid`, `json`, `jsonb`, `regclass` | - |
//! | `Array(ArrayElemTypeDef::SquareBracket(inner, size))`, `AngleBracket` | element's TypeName with `array_dims += 1` (declared sizes are ignored like PG; `int[3]` is `int[]`) | - |
//! | `Custom(ObjectName, modifiers: Vec<String>)` | the (schema-qualified) name; `quoted` = first identifier had a quote style; numeric modifiers parsed to i32 (non-numeric -> 42601) | |
//! | anything else (`Binary`, `Varbinary`, `Blob`, `Clob`, `Tinyint`, `Unsigned`, `Struct`, `Map`, `Nested`, `Enum` inline, `Set`, `Datetime64`, `LowCardinality`, ... = other dialects) | - | 42704 `type "<lower-case spelling>" does not exist` with position (PG's grammar treats unknown words as generic type names, so `tinyint` is a missing type, not a syntax error) |
//!
//! `%TYPE` references (`DataType::Custom` with `%TYPE`?) are 0A000 (`%TYPE`).
//! Serial pseudo-types (`serial`, `bigserial`, `smallserial` and `serial2/4/8`) are NOT resolved here:
//! `ddl_table` intercepts them before calling this module.
use pgarbor_catalog::errors as catalog_errors;
use pgarbor_common::{PgError, Result};
use pgarbor_types::datetime::interval_fields as ivf;
use pgarbor_types::names::{lookup_type_name, resolve_type_name, TypeName};
use pgarbor_types::{TypeEnv, TypeId};
use sqlparser::ast::{
    ArrayElemTypeDef, CharLengthUnits, CharacterLength, DataType, ExactNumberInfo, IntervalFields, ObjectName,
    ObjectNamePart, TimezoneInfo,
};

use super::context::Binder;
use crate::diag;
use crate::names::QualName;

/// A resolved column/cast type: id plus the declared array dimension count (`attndims`).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedType {
    pub id: TypeId,
    /// Number of `[]` suffixes written (0 for non-array declarations; `int[][]` -> 2).
    pub ndims: i32,
}

/// Convert a sqlparser data type to a `TypeName` (table above). `pos` is the type's position for
/// errors. Does not touch the catalog.
pub fn data_type_to_type_name(b: &mut Binder, dt: &DataType, pos: Option<u32>) -> Result<TypeName> {
    let tn = match dt {
        DataType::Int(l) | DataType::Integer(l) => {
            no_args(*l, pos)?;
            named("integer", Vec::new())
        }
        DataType::Int4(l) => {
            no_args(*l, pos)?;
            named("int4", Vec::new())
        }
        DataType::SmallInt(l) | DataType::Int2(l) => {
            no_args(*l, pos)?;
            named("smallint", Vec::new())
        }
        DataType::BigInt(l) | DataType::Int8(l) => {
            no_args(*l, pos)?;
            named("bigint", Vec::new())
        }
        DataType::Real | DataType::Float4 => named("real", Vec::new()),
        DataType::DoublePrecision | DataType::Float8 => named("double precision", Vec::new()),
        DataType::Double(info) => {
            exact_no_args(info, pos)?;
            named("double precision", Vec::new())
        }
        DataType::Float(info) => match info {
            ExactNumberInfo::None => named("double precision", Vec::new()),
            // The `float(p)` precision rules (1..=24 real, 25..=53 double, errors) live in
            // `resolve_type_name`, which handles the keyword "float" with one modifier.
            ExactNumberInfo::Precision(p) => named("float", vec![to_i32(*p)]),
            ExactNumberInfo::PrecisionAndScale(_, _) => return Err(diag::syntax_error_near(",", pos)),
        },
        DataType::Numeric(info) | DataType::Decimal(info) | DataType::Dec(info) => {
            named("numeric", exact_mods(info))
        }
        DataType::Bool | DataType::Boolean => named("boolean", Vec::new()),
        DataType::Char(l) | DataType::Character(l) => named("character", char_mods(l, pos)?),
        DataType::Varchar(l) | DataType::CharVarying(l) | DataType::CharacterVarying(l) => {
            named("character varying", char_mods(l, pos)?)
        }
        DataType::Text => named("text", Vec::new()),
        DataType::Bytea => named("bytea", Vec::new()),
        DataType::Uuid => named("uuid", Vec::new()),
        DataType::JSON => named("json", Vec::new()),
        DataType::JSONB => named("jsonb", Vec::new()),
        DataType::Regclass => named("regclass", Vec::new()),
        DataType::Trigger => named("trigger", Vec::new()),
        // sqlparser has dedicated variants for these; PG resolves them as ordinary catalog names.
        DataType::TsVector => named("tsvector", Vec::new()),
        DataType::TsQuery => named("tsquery", Vec::new()),
        DataType::Date => named("date", Vec::new()),
        DataType::Time(p, tz) => named(&time_name("time", tz), opt_mods(*p)),
        DataType::Timestamp(p, tz) => named(&time_name("timestamp", tz), opt_mods(*p)),
        DataType::Interval { fields, precision } => TypeName {
            name: "interval".to_string(),
            typmods: opt_mods(*precision),
            interval_range: fields.as_ref().map(interval_range_bits),
            ..TypeName::default()
        },
        // `point '(1,2)'` literals; the catalog resolves the name like any other.
        DataType::GeometricType(kind) => named(&kind.to_string(), Vec::new()),
        DataType::Bit(n) => named("bit", opt_mods(*n)),
        DataType::BitVarying(n) | DataType::VarBit(n) => named("bit varying", opt_mods(*n)),
        DataType::Custom(name, mods) => custom_type_name(b, name, mods, pos)?,
        DataType::Array(elem) => array_element_name(b, elem, pos)?,
        // Other dialects' types and `unsigned`/`tinyint`/... are unknown words to PostgreSQL.
        _ => return Err(type_not_exist(&other_base_name(dt), pos)),
    };
    Ok(tn)
}

/// A `TypeName` with the given lower-case spelling and typmods.
fn named(name: &str, typmods: Vec<i32>) -> TypeName {
    TypeName { name: name.to_string(), typmods, ..TypeName::default() }
}

/// `u64` source value clamped to `i32` (a larger declared value then fails in `typmod_in` with the
/// usual range error rather than wrapping).
fn to_i32(v: u64) -> i32 {
    if v > i32::MAX as u64 {
        i32::MAX
    } else {
        v as i32
    }
}

/// Optional single length/precision as typmods.
fn opt_mods(v: Option<u64>) -> Vec<i32> {
    match v {
        Some(x) => vec![to_i32(x)],
        None => Vec::new(),
    }
}

/// Integer-family and similar names take no parenthesized argument in PostgreSQL.
fn no_args(len: Option<u64>, pos: Option<u32>) -> Result<()> {
    match len {
        None => Ok(()),
        Some(_) => Err(diag::syntax_error_near("(", pos)),
    }
}

fn exact_no_args(info: &ExactNumberInfo, pos: Option<u32>) -> Result<()> {
    match info {
        ExactNumberInfo::None => Ok(()),
        _ => Err(diag::syntax_error_near("(", pos)),
    }
}

/// `numeric(p)` / `numeric(p, s)` modifiers (scale may be negative since PG 15).
fn exact_mods(info: &ExactNumberInfo) -> Vec<i32> {
    match info {
        ExactNumberInfo::None => Vec::new(),
        ExactNumberInfo::Precision(p) => vec![to_i32(*p)],
        ExactNumberInfo::PrecisionAndScale(p, s) => {
            let scale = (*s).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
            vec![to_i32(*p), scale]
        }
    }
}

/// `char(n)` / `varchar(n)` length. `MAX` and the CHARACTERS/OCTETS units are not PostgreSQL syntax.
fn char_mods(len: &Option<CharacterLength>, pos: Option<u32>) -> Result<Vec<i32>> {
    match len {
        None => Ok(Vec::new()),
        Some(CharacterLength::Max) => Err(diag::syntax_error_near("max", pos)),
        Some(CharacterLength::IntegerLength { length, unit }) => {
            match unit {
                None => {}
                Some(CharLengthUnits::Characters) => return Err(diag::syntax_error_near("characters", pos)),
                Some(CharLengthUnits::Octets) => return Err(diag::syntax_error_near("octets", pos)),
            }
            Ok(vec![to_i32(*length)])
        }
    }
}

/// `time`/`timestamp` base name with the zone clause (`timestamptz`/`timetz` shorthands included).
fn time_name(base: &str, tz: &TimezoneInfo) -> String {
    match tz {
        TimezoneInfo::WithTimeZone | TimezoneInfo::Tz => format!("{base} with time zone"),
        TimezoneInfo::None | TimezoneInfo::WithoutTimeZone => format!("{base} without time zone"),
    }
}

/// `datetime::interval_fields` range bits for `INTERVAL <fields>` (PG `INTERVAL_MASK` combinations).
fn interval_range_bits(fields: &IntervalFields) -> i32 {
    match fields {
        IntervalFields::Year => ivf::YEAR,
        IntervalFields::Month => ivf::MONTH,
        IntervalFields::Day => ivf::DAY,
        IntervalFields::Hour => ivf::HOUR,
        IntervalFields::Minute => ivf::MINUTE,
        IntervalFields::Second => ivf::SECOND,
        IntervalFields::YearToMonth => ivf::YEAR | ivf::MONTH,
        IntervalFields::DayToHour => ivf::DAY | ivf::HOUR,
        IntervalFields::DayToMinute => ivf::DAY | ivf::HOUR | ivf::MINUTE,
        IntervalFields::DayToSecond => ivf::DAY | ivf::HOUR | ivf::MINUTE | ivf::SECOND,
        IntervalFields::HourToMinute => ivf::HOUR | ivf::MINUTE,
        IntervalFields::HourToSecond => ivf::HOUR | ivf::MINUTE | ivf::SECOND,
        IntervalFields::MinuteToSecond => ivf::MINUTE | ivf::SECOND,
    }
}

/// Lower-case base word of a type that PostgreSQL does not know (`binary(10)` -> `binary`).
fn other_base_name(dt: &DataType) -> String {
    let text = dt.to_string().to_lowercase();
    let cut = text.find(['(', '<', '[']).unwrap_or(text.len());
    let base = text[..cut].trim();
    if base.is_empty() {
        text.trim().to_string()
    } else {
        base.to_string()
    }
}

/// 42704 `type "<name>" does not exist` at `pos`.
fn type_not_exist(name: &str, pos: Option<u32>) -> PgError {
    diag::with_position(catalog_errors::type_does_not_exist(name), pos)
}

/// Rejects a 3-part name whose database is not the connected one (`diag::cross_database`).
pub(super) fn check_database(b: &Binder, qn: &QualName) -> Result<()> {
    match &qn.catalog {
        Some(c) if *c != b.ctx.session.database => {
            let mut full = c.clone();
            if let Some(s) = &qn.schema {
                full.push('.');
                full.push_str(s);
            }
            full.push('.');
            full.push_str(&qn.name);
            Err(diag::cross_database(&full, qn.pos))
        }
        _ => Ok(()),
    }
}

/// A user/catalog type name (`mood`, `public.mood`, `"MyType"`, `int4`, `nope(3)`). Modifiers must
/// be integers (`mood(abc)` -> 42601 at the modifier).
fn custom_type_name(b: &mut Binder, name: &ObjectName, mods: &[String], pos: Option<u32>) -> Result<TypeName> {
    let quoted = matches!(name.0.last(), Some(ObjectNamePart::Identifier(id)) if id.quote_style.is_some());
    let qn = b.qual(name)?;
    check_database(b, &qn)?;
    let mut typmods = Vec::with_capacity(mods.len());
    for m in mods {
        let v = m.trim().parse::<i32>().map_err(|_| diag::syntax_error_near(m, pos))?;
        typmods.push(v);
    }
    Ok(TypeName {
        schema: qn.schema,
        name: qn.name,
        quoted,
        typmods,
        array_dims: 0,
        interval_range: None,
        deferred_typmod: None,
    })
}

/// `elem[]`, `elem ARRAY`, `elem ARRAY[n]`, `ARRAY<elem>`: the element name with one more dimension.
/// Declared sizes are ignored, as in PostgreSQL.
fn array_element_name(b: &mut Binder, elem: &ArrayElemTypeDef, pos: Option<u32>) -> Result<TypeName> {
    let inner = match elem {
        ArrayElemTypeDef::SquareBracket(inner, _)
        | ArrayElemTypeDef::AngleBracket(inner)
        | ArrayElemTypeDef::Qualified(inner, _) => inner,
        ArrayElemTypeDef::None => return Err(diag::syntax_error_near("array", pos)),
        ArrayElemTypeDef::Parenthesis(_) => return Err(type_not_exist("array", pos)),
    };
    let mut tn = data_type_to_type_name(b, inner, pos)?;
    tn.array_dims = tn.array_dims.saturating_add(1);
    Ok(tn)
}

/// `data_type_to_type_name` + `pgarbor_types::names::resolve_type_name(b.env, ..)`; errors from the
/// resolver (42704 `type "x" does not exist`, 22023 typmod errors, ...) get `pos` attached when they
/// have none. A multi-dimensional array type resolves to the 1-D array type of the element
/// (`int[][]` is `_int4`, `ndims = 2`).
pub fn resolve_data_type(b: &mut Binder, dt: &DataType, pos: Option<u32>) -> Result<ResolvedType> {
    resolve_data_type_with(b, dt, pos, resolve_type_name)
}

/// [`resolve_data_type`] for the places PG resolves a type with `LookupTypeName` (routine parameter
/// and RETURNS types): a shell type is accepted and comes back as its own OID.
pub fn lookup_data_type(b: &mut Binder, dt: &DataType, pos: Option<u32>) -> Result<ResolvedType> {
    resolve_data_type_with(b, dt, pos, lookup_type_name)
}

fn resolve_data_type_with(
    b: &mut Binder,
    dt: &DataType,
    pos: Option<u32>,
    resolve: fn(&dyn TypeEnv, &TypeName) -> Result<TypeId>,
) -> Result<ResolvedType> {
    if let DataType::Custom(name, _) = dt
        && let Some(parts) = pct_type_parts(b, name) {
            return resolve_pct_type(b, &parts, pos);
        }
    let tn = data_type_to_type_name(b, dt, pos)?;
    // Naming a schema needs USAGE on it (PG `LookupExplicitNamespace`).
    if let Some(schema) = tn.schema.as_deref()
        && b.expanding_views.is_empty() && b.check_as.is_none() && !matches!(schema, "pg_catalog" | "information_schema" | "pg_temp") {
            match b.env.namespace_for_use(schema) {
                Err(e) if e.sqlstate == pgarbor_common::SqlState::INSUFFICIENT_PRIVILEGE => return Err(diag::with_position(e, pos)),
                _ => {}
            }
        }
    let ndims = tn.array_dims as i32;
    // PG (gram.y `opt_float`) reports a bad `float(p)` precision at the precision literal.
    let error_pos = match dt {
        DataType::Float(ExactNumberInfo::Precision(_)) => float_precision_position(b.src, pos).or(pos),
        _ => pos,
    };
    let id = resolve(b.env, &tn).map_err(|e| diag::with_position(e, error_pos))?;
    Ok(ResolvedType { id, ndims })
}

/// Position of a user type name written in `dt`, for statements that carry no type position.
pub(super) fn custom_type_pos(b: &Binder, dt: &DataType) -> Option<u32> {
    match dt {
        DataType::Custom(name, _) => b.pos_span(name.0.first()?.as_ident()?.span),
        DataType::Array(ArrayElemTypeDef::SquareBracket(inner, _)) => custom_type_pos(b, inner),
        _ => None,
    }
}

/// Position of the precision literal in `float(p)` whose `float` keyword starts at `pos`.
fn float_precision_position(src: &crate::source::SourceMap, pos: Option<u32>) -> Option<u32> {
    let text = src.text();
    let start = text.char_indices().nth(pos?.checked_sub(1)? as usize).map(|(byte, _)| byte)?;
    let open = start + text[start..].find('(')?;
    let rest = &text[open + 1..];
    let blanks = rest.len() - rest.trim_start().len();
    Some(src.pos_of_byte(open + 1 + blanks))
}

/// The parts of a `rel.col%TYPE` reference (`parser_rewrite_ddl_fn::pct_type_refs`).
pub(super) fn pct_type_parts(b: &Binder, name: &ObjectName) -> Option<Vec<String>> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => match b.syntax_marker(id.span) {
            Some(crate::table_layout::SyntaxMarker::PctType(parts)) => Some(parts.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// `[schema.]table.column%TYPE`: the column's type (parse_type.c `typenameType` with `pct_type`), with
/// the NOTICE `type reference t.c%TYPE converted to integer`. 42P01 for a missing table, 42703 for a
/// missing column; the reference needs two or three names.
fn resolve_pct_type(b: &mut Binder, parts: &[String], pos: Option<u32>) -> Result<ResolvedType> {
    let written = format!("{}%TYPE", parts.join("."));
    let (schema, table, column) = match parts {
        [t, c] => (None, t.as_str(), c.as_str()),
        [s, t, c] => (Some(s.as_str()), t.as_str(), c.as_str()),
        _ => {
            return Err(diag::with_position(
                PgError::new(
                    pgarbor_common::SqlState::SYNTAX_ERROR,
                    format!("improper %TYPE reference (too many dotted names): {written}"),
                ),
                pos,
            ))
        }
    };
    let found = match b.env.lookup_class(schema, table)? {
        Some(pgarbor_catalog::snapshot::ClassRef::Relation(oid)) => b.env.snapshot().relation(oid),
        _ => None,
    };
    // PG raises the missing-relation error from the catalog lookup, which carries no location; the
    // missing-column error is raised by the type resolver and points at the type name.
    let Some(rel) = found else {
        return Err(catalog_errors::relation_does_not_exist(schema, table));
    };
    let Some(col) = rel.column_by_name(column) else {
        return Err(diag::with_position(
            catalog_errors::column_of_relation_does_not_exist(column, table),
            pos,
        ));
    };
    let ty = col.type_id;
    let ndims = col.ndims;
    let shown = pgarbor_types::names::format_type(b.env, ty.oid, -1)?;
    b.notice(
        PgError::new(
            pgarbor_common::SqlState::SUCCESSFUL_COMPLETION,
            format!("type reference {written} converted to {shown}"),
        )
        .with_severity(pgarbor_common::Severity::Notice),
    );
    Ok(ResolvedType { id: TypeId::new(ty.oid, -1), ndims })
}

/// Resolve a type referenced by a (possibly schema-qualified) name: `CREATE TABLE t(c mood)`,
/// `x::public.mood`, `DROP TYPE`. Uses `Binder::qual` then `b.env.lookup_type(schema, name)` ->
/// 42704 `type "mood" does not exist`; a relation name resolves to its rowtype (composite) via
/// `TypeEnv::type_by_name`. Shell/pseudo-type restrictions are the caller's.
pub fn resolve_type_by_name(b: &mut Binder, name: &ObjectName) -> Result<TypeId> {
    let qn = b.qual(name)?;
    check_database(b, &qn)?;
    match b.env.lookup_type(qn.schema.as_deref(), &qn.name)? {
        Some(oid) => Ok(TypeId::new(oid, -1)),
        None => Err(diag::with_position(catalog_errors::type_does_not_exist(&qn.display()), qn.pos)),
    }
}

/// True for the pseudo-types that cannot be column types (`record`, `anyelement`, `void`, `unknown`,
/// `cstring`, `internal`, ...): `CREATE TABLE t (c anyelement)` -> 42P16 `column "c" has
/// pseudo-type anyelement`. Helper for DDL binders. Fully implemented.
pub fn is_pseudo_type(oid: pgarbor_common::Oid) -> bool {
    use pgarbor_types::oids;
    matches!(
        oid,
        oids::RECORD
            | oids::UNKNOWN
            | oids::VOID
            | oids::CSTRING
            | oids::INTERNAL
            | oids::ANYELEMENT
            | oids::ANYARRAY
            | oids::ANYNONARRAY
            | oids::ANYENUM
    )
}

#[cfg(test)]
#[path = "types_tests.rs"]
mod tests;
