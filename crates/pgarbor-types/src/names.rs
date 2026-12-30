//! SQL type names ↔ type OIDs: parsing type names written in SQL and PG's `format_type`
//! (TYPE-02). Lease TYP-01.
//!
//! PG18 reference: `src/backend/parser/gram.y` (SimpleTypename, GenericType, Numeric, Character,
//! ConstDatetime, ConstInterval, opt_float), `parser/parse_type.c` (`typenameTypeIdAndMod`,
//! `typenameTypeMod`), `utils/adt/format_type.c` (`format_type_extended`, `printTypmod`).
//!
//! `resolve_type_name(env, tn)`: maps the SQL spelling to a type OID, then computes the typmod with
//! `typmod::typmod_in`, then applies array bounds (`int[]`, `int[3][4]` → the array type; bounds are
//! ignored like PG). Accepted spellings (case-insensitive, already lower-cased by the binder unless quoted):
//! `smallint|int2`, `int|integer|int4`, `bigint|int8`, `real|float4`, `double precision|float8`,
//! `float` (no p → float8; `float(p)`: 1..=24 → float4, 25..=53 → float8, p < 1 → 22023
//! `precision for type float must be at least 1 bit`, p > 53 → 22023
//! `precision for type float must be less than 54 bits`), `numeric|decimal|dec[(p[,s])]`,
//! `boolean|bool`, `char|character[(n)]` → bpchar with DEFAULT LENGTH 1 when no n (typmod 5),
//! `char varying|character varying|varchar[(n)]`, `bpchar[(n)]` (no default length), `text`, `name`,
//! quoted `"char"` (`TypeName::quoted`) → the 1-byte "char" type (18), `bytea`, `date`,
//! `time[(p)] [without time zone]`, `time[(p)] with time zone|timetz`, `timestamp[(p)] [without time zone]`,
//! `timestamp[(p)] with time zone|timestamptz`, `interval [fields] [(p)]` (fields → `interval_fields`
//! range bits, e.g. YEAR → YEAR, DAY TO SECOND → DAY|HOUR|MINUTE|SECOND), `bit[(n)]` (default 1),
//! `bit varying|varbit`, `json`, `jsonb`, `uuid`, `oid`, `regclass`..., and any other catalog `typname`
//! via `env.type_by_name(schema, name)` (user enums/domains/composites, `_int4`, `int4range`...).
//! Unknown → 42704 `type "nosuchtype" does not exist`; typmod on a type without typmodin → 42601
//! `type modifier is not allowed for type "text"`. `serial`/`bigserial`/`smallserial` are NOT types:
//! the DDL binder expands them; here they resolve to 42704.
//!
//! `format_type(env, oid, typmod)` (PG `format_type_extended` with FORMAT_TYPE_TYPEMOD_GIVEN when
//! typmod >= 0), oracle-verified: varchar typmod 14 → `character varying(10)`; numeric (10,2) →
//! `numeric(10,2)`; timestamptz typmod 3 → `timestamp(3) with time zone`; `_int4` → `integer[]`;
//! bpchar typmod 5 → `character(1)`, bpchar no typmod → `bpchar`; interval YEAR → `interval year`;
//! float8 → `double precision`; time typmod 2 → `time(2) without time zone`; oid 0 → `-`; unknown oid →
//! `???`; `_varchar` typmod 14 → `character varying(10)[]`; bit typmod 5 → `bit(5)`; timetz →
//! `time with time zone`; `"char"` → `"char"`; int2 → `smallint`; int8 → `bigint`; bool → `boolean`;
//! float4 → `real`; timestamp → `timestamp without time zone`; varbit → `bit varying`. User types are
//! printed schema-qualified when not visible in the search path (`env.type_by_name(None, name) != Some(oid)`)
//! and quoted with `text::format::quote_identifier` when needed.
use crate::catalog_data::builtin_type;
use crate::context::{RegKind, TypeEnv};
use crate::datetime::interval_fields as ivf;
use crate::datum::TypeId;
use crate::oids;
use crate::registry;
use crate::text::format::quote_identifier;
use crate::typmod;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// A type name as written in SQL (produced by pgarbor-sql from sqlparser's AST).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeName {
    /// Explicit schema qualification, if any.
    pub schema: Option<String>,
    /// Lower-cased (unless quoted) multi-word SQL spelling, single spaces: `"double precision"`,
    /// `"character varying"`, `"timestamp with time zone"`, `"int4"`, `"mytype"`.
    pub name: String,
    /// The name was a quoted identifier (`"char"`, `"MyType"`): no SQL keyword aliasing.
    pub quoted: bool,
    /// Integer type modifiers in order (`varchar(10)` → [10]; `numeric(10,2)` → [10, 2]).
    pub typmods: Vec<i32>,
    /// A type modifier that is not an integer (`foo(A)`). PG reads it as an expression and refuses
    /// it only after the type name is found, so an unknown type still reports 42704 first.
    pub deferred_typmod: Option<Box<DeferredTypmod>>,
    /// Number of `[]` suffixes (0 = not an array).
    pub array_dims: u32,
    /// Interval field restriction as `datetime::interval_fields` range bits (None = full range).
    pub interval_range: Option<i32>,
}

/// The non-integer type modifier kinds PG's `typenameTypeMod` tells apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeferredTypmod {
    /// A bare or quoted identifier: PG hands its text to the type's typmodin.
    Identifier(String),
    /// Any other expression: PG refuses it (42601).
    Expression,
}

impl TypeName {
    /// PG `TypeNameToString`: the name as the grammar stores it, where a keyword spelling stands for
    /// its `pg_catalog` type (`int` is `pg_catalog.int4`) and an array ends in one `[]`.
    pub fn grammar_text(&self) -> String {
        let keyword = if self.schema.is_none() && !self.quoted { self.keyword_type() } else { None };
        let mut s = match keyword.and_then(builtin_type) {
            Some(t) => format!("pg_catalog.{}", t.name),
            None => written_name(self),
        };
        if self.array_dims > 0 {
            s.push_str("[]");
        }
        s
    }

    /// The type a keyword spelling of gram.y (`SystemTypeName`) stands for.
    fn keyword_type(&self) -> Option<Oid> {
        Some(match self.name.as_str() {
            "float" if self.typmods.first().is_some_and(|p| *p <= 24) => oids::FLOAT4,
            "float" => oids::FLOAT8,
            "char" | "character" | "nchar" | "national char" | "national character" => oids::BPCHAR,
            "varchar" => oids::VARCHAR,
            "bit" => oids::BIT,
            "numeric" => oids::NUMERIC,
            "time" => oids::TIME,
            "timestamp" => oids::TIMESTAMP,
            "interval" => oids::INTERVAL,
            "json" => oids::JSON,
            other => return simple_alias(other),
        })
    }
}

fn syntax_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, msg)
}

fn written_name(tn: &TypeName) -> String {
    match &tn.schema {
        Some(s) => format!("{}.{}", s, tn.name),
        None => tn.name.clone(),
    }
}

fn not_exist(tn: &TypeName) -> PgError {
    // PG TypeNameToString: the name as written, one `[]` per array dimension, no type modifiers.
    let mut n = written_name(tn);
    for _ in 0..tn.array_dims {
        n.push_str("[]");
    }
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{n}\" does not exist"))
}

/// Types that have a `typmodin` function in pg_type (their array types share it).
fn has_typmodin(oid: Oid) -> bool {
    matches!(
        oid,
        oids::BPCHAR
            | oids::VARCHAR
            | oids::NUMERIC
            | oids::TIME
            | oids::TIMETZ
            | oids::TIMESTAMP
            | oids::TIMESTAMPTZ
            | oids::INTERVAL
            | oids::BIT
            | oids::VARBIT
    )
}

/// SQL keyword spellings that map to a fixed catalog type (gram.y), independent of search_path.
fn simple_alias(name: &str) -> Option<Oid> {
    Some(match name {
        "smallint" => oids::INT2,
        "int" | "integer" => oids::INT4,
        "bigint" => oids::INT8,
        "real" => oids::FLOAT4,
        "double precision" => oids::FLOAT8,
        "decimal" | "dec" => oids::NUMERIC,
        "boolean" => oids::BOOL,
        "character varying" | "char varying" | "national character varying" | "national char varying"
        | "nchar varying" => oids::VARCHAR,
        "bit varying" => oids::VARBIT,
        "time without time zone" => oids::TIME,
        "time with time zone" => oids::TIMETZ,
        "timestamp without time zone" => oids::TIMESTAMP,
        "timestamp with time zone" => oids::TIMESTAMPTZ,
        _ => return None,
    })
}

/// PG `intervaltypmodin` semantics (a precision above 6 is only a WARNING there; clamped here).
fn interval_typmod(range: Option<i32>, mods: &[i32]) -> Result<i32> {
    if range.is_none() && mods.is_empty() {
        return Ok(-1);
    }
    if mods.len() > 1 {
        return Err(syntax_err("invalid INTERVAL type modifier"));
    }
    let precision = match mods.first() {
        None => ivf::FULL_PRECISION,
        Some(&p) if p < 0 => {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("INTERVAL({p}) precision must not be negative"),
            ))
        }
        Some(&p) if p > 6 => 6,
        Some(&p) => p,
    };
    let range = range.unwrap_or(ivf::FULL_RANGE);
    if range == ivf::FULL_RANGE && precision == ivf::FULL_PRECISION {
        return Ok(-1);
    }
    Ok((range << 16) | precision)
}

/// Resolve a SQL type name (see module docs). A shell type is an error (PG `typenameType`).
// CONTRACT
pub fn resolve_type_name(env: &dyn TypeEnv, tn: &TypeName) -> Result<TypeId> {
    let ty = lookup_type_name(env, tn)?;
    if env.type_info(ty.oid).is_some_and(|t| t.is_shell()) {
        return Err(only_a_shell(&written_name(tn)));
    }
    Ok(ty)
}

/// 42704 for using a shell type.
pub fn only_a_shell(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{name}\" is only a shell"))
}

/// [`resolve_type_name`] that also finds shell types (PG `LookupTypeName`).
pub fn lookup_type_name(env: &dyn TypeEnv, tn: &TypeName) -> Result<TypeId> {
    let mut mods: &[i32] = &tn.typmods;
    let name = tn.name.as_str();
    let keyword = tn.schema.is_none() && !tn.quoted;

    let mut default_typmod: Option<i32> = None;
    let mut oid: Option<Oid> = None;
    if keyword {
        match name {
            "float" => {
                let o = match mods {
                    [] => oids::FLOAT8,
                    [p] => {
                        if *p < 1 {
                            return Err(PgError::new(
                                SqlState::INVALID_PARAMETER_VALUE,
                                "precision for type float must be at least 1 bit",
                            ));
                        } else if *p <= 24 {
                            oids::FLOAT4
                        } else if *p <= 53 {
                            oids::FLOAT8
                        } else {
                            return Err(PgError::new(
                                SqlState::INVALID_PARAMETER_VALUE,
                                "precision for type float must be less than 54 bits",
                            ));
                        }
                    }
                    _ => return Err(syntax_err("syntax error at or near \",\"")),
                };
                oid = Some(o);
                mods = &[];
            }
            "char" | "character" | "nchar" | "national char" | "national character" => {
                oid = Some(oids::BPCHAR);
                default_typmod = Some(1 + 4);
            }
            "bit" => {
                oid = Some(oids::BIT);
                default_typmod = Some(1);
            }
            _ => oid = simple_alias(name),
        }
    }
    let oid = match oid {
        Some(o) => o,
        None => env.type_by_name_checked(tn.schema.as_deref(), name)?.ok_or_else(|| not_exist(tn))?,
    };

    let vector_input = env
        .type_info(oid)
        .map(|t| t.input)
        .filter(|i| crate::contrib::vector::is_vector_input(i));
    if let Some(kind) = tn.deferred_typmod.as_deref() {
        if env.type_info(oid).is_some_and(|t| t.input == "shell_in") {
            return Err(syntax_err(format!("type modifier cannot be specified for shell type \"{}\"", written_name(tn))));
        }
        if !has_typmodin(env.typmod_like(oid)) && vector_input.is_none() {
            return Err(syntax_err(format!("type modifier is not allowed for type \"{}\"", written_name(tn))));
        }
        return Err(match kind {
            DeferredTypmod::Expression => syntax_err("type modifiers must be simple constants or identifiers"),
            DeferredTypmod::Identifier(ident) => PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type integer: \"{ident}\"")),
        });
    }
    let typmod_v = if oid == oids::INTERVAL {
        interval_typmod(tn.interval_range, mods)?
    } else if mods.is_empty() {
        default_typmod.unwrap_or(-1)
    } else if env.type_info(oid).is_some_and(|t| t.input == "shell_in") {
        return Err(syntax_err(format!("type modifier cannot be specified for shell type \"{}\"", written_name(tn))));
    } else if let Some(input) = vector_input {
        crate::contrib::vector::vector_typmod_in(input, mods)?
    } else if !has_typmodin(env.typmod_like(oid)) {
        return Err(syntax_err(format!("type modifier is not allowed for type \"{}\"", written_name(tn))));
    } else {
        typmod::typmod_in(env.typmod_like(oid), mods)?.0
    };

    if tn.array_dims > 0 {
        let arr = registry::array_type_of(env, oid).ok_or_else(|| not_exist(tn))?;
        return Ok(TypeId::new(arr, typmod_v));
    }
    Ok(TypeId::new(oid, typmod_v))
}


#[path = "names_format.rs"]
mod names_format;
pub use names_format::{display_name, format_type, format_type_be_qualified, parse_type_string};
pub(crate) use names_format::is_no_type_string;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::builtin_env;

    #[test]
    fn type_string_syntax_error_reports_token_offset_and_context() {
        let env = builtin_env();
        let e = parse_type_string(env, "syntax error ((").expect_err("syntax error expected");
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.position, Some(8));
        assert_eq!(e.context.as_deref(), Some("invalid type name \"syntax error ((\""));
    }

    #[test]
    fn forced_qualification_keeps_keyword_types_bare() {
        let env = builtin_env();
        for (oid, expected) in [
            (oids::INT4, "integer"),
            (oids::FLOAT8, "double precision"),
            (oids::DATE, "pg_catalog.date"),
            (oids::TEXT, "pg_catalog.text"),
        ] {
            assert_eq!(format_type_be_qualified(env, oid).expect("type"), expected, "oid {oid}");
        }
    }

    #[test]
    fn type_string_errors_quote_the_input_as_written() {
        let env = builtin_env();
        for (text, message) in [
            ("", "invalid type name \"\""),
            ("  ", "invalid type name \"  \""),
            ("a B", "syntax error at or near \"B\""),
            ("SELECT", "syntax error at or near \"SELECT\""),
        ] {
            let e = parse_type_string(env, text).expect_err(text);
            assert_eq!((e.sqlstate, e.message.as_str()), (SqlState::SYNTAX_ERROR, message), "{text:?}");
        }
    }

    fn tn(name: &str, mods: &[i32]) -> TypeName {
        TypeName { name: name.to_string(), typmods: mods.to_vec(), ..Default::default() }
    }

    #[test]
    fn grammar_text_spells_keywords_as_catalog_types() {
        for (name, text) in [
            ("int", "pg_catalog.int4"),
            ("int4", "int4"),
            ("double precision", "pg_catalog.float8"),
            ("character", "pg_catalog.bpchar"),
            ("ms_m", "ms_m"),
        ] {
            assert_eq!(tn(name, &[]).grammar_text(), text);
        }
        assert_eq!(tn("float", &[10]).grammar_text(), "pg_catalog.float4");
        assert_eq!(TypeName { array_dims: 2, ..tn("int", &[]) }.grammar_text(), "pg_catalog.int4[]");
        assert_eq!(TypeName { quoted: true, ..tn("int", &[]) }.grammar_text(), "int");
        assert_eq!(TypeName { schema: Some("s".into()), ..tn("int", &[]) }.grammar_text(), "s.int");
    }

    #[test]
    fn format_acceptance() {
        let e = builtin_env();
        assert_eq!(format_type(e, 1043, 14).unwrap(), "character varying(10)");
        assert_eq!(format_type(e, 1700, ((10 << 16) | 2) + 4).unwrap(), "numeric(10,2)");
        assert_eq!(format_type(e, 1184, 3).unwrap(), "timestamp(3) with time zone");
        assert_eq!(format_type(e, 1083, 2).unwrap(), "time(2) without time zone");
        assert_eq!(format_type(e, 1007, -1).unwrap(), "integer[]");
        assert_eq!(format_type(e, 1015, 14).unwrap(), "character varying(10)[]");
        assert_eq!(format_type(e, 1042, 5).unwrap(), "character(1)");
        assert_eq!(format_type(e, 1042, -1).unwrap(), "bpchar");
        assert_eq!(format_type(e, 0, -1).unwrap(), "-");
        assert_eq!(format_type(e, 999_999_999, -1).unwrap(), "???");
        assert_eq!(format_type(e, 18, -1).unwrap(), "\"char\"");
        assert_eq!(format_type(e, 701, -1).unwrap(), "double precision");
        assert_eq!(format_type(e, 1560, 5).unwrap(), "bit(5)");
        assert_eq!(format_type(e, 1562, -1).unwrap(), "bit varying");
        assert_eq!(display_name(e, 1042), "character");
        assert_eq!(display_name(e, 25), "text");
    }

    #[test]
    fn resolve_acceptance() {
        let e = builtin_env();
        assert_eq!(resolve_type_name(e, &tn("character varying", &[10])).unwrap(), TypeId::new(1043, 14));
        assert_eq!(resolve_type_name(e, &tn("char", &[])).unwrap(), TypeId::new(1042, 5));
        let mut q = tn("char", &[]);
        q.quoted = true;
        assert_eq!(resolve_type_name(e, &q).unwrap(), TypeId::new(18, -1));
        assert_eq!(resolve_type_name(e, &tn("float", &[25])).unwrap().oid, 701);
        assert_eq!(resolve_type_name(e, &tn("float", &[24])).unwrap().oid, 700);
        assert_eq!(resolve_type_name(e, &tn("float", &[0])).unwrap_err().sqlstate.code(), "22023");
        assert_eq!(resolve_type_name(e, &tn("float", &[54])).unwrap_err().sqlstate.code(), "22023");
        let err = resolve_type_name(e, &tn("nosuchtype", &[])).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42704");
        assert_eq!(err.message, "type \"nosuchtype\" does not exist");
        // a generic name's identifier modifier is read, and the unknown type is reported first
        let mut foo = tn("foo", &[]);
        foo.deferred_typmod = Some(Box::new(DeferredTypmod::Identifier("a".into())));
        assert_eq!(resolve_type_name(e, &foo).unwrap_err().message, "type \"foo\" does not exist");
        let mut int4 = tn("int4", &[]);
        int4.deferred_typmod = Some(Box::new(DeferredTypmod::Identifier("a".into())));
        let err = resolve_type_name(e, &int4).unwrap_err();
        assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42601", "type modifier is not allowed for type \"int4\""));
        for (spec, code, msg) in [
            ("bpchar(foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("numeric(10, foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("bit(foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("bit varying(foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("bit(1+1)", "42601", "type modifiers must be simple constants or identifiers"),
            ("bit varying(1+1)", "42601", "type modifiers must be simple constants or identifiers"),
            ("numeric(foo, 1+1)", "42601", "type modifiers must be simple constants or identifiers"),
            ("timetz(foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("timestamptz(foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("pg_catalog.varchar(foo)", "22P02", "invalid input syntax for type integer: \"foo\""),
            ("bpchar(\"Foo\")", "22P02", "invalid input syntax for type integer: \"Foo\""),
            ("int4(foo)", "42601", "type modifier is not allowed for type \"int4\""),
            ("foo(A)", "42704", "type \"foo\" does not exist"),
        ] {
            let err = parse_type_string(e, spec).unwrap_err();
            assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, msg), "{spec}");
        }
        let err = resolve_type_name(e, &tn("text", &[5])).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "type modifier is not allowed for type \"text\"");
        assert_eq!(resolve_type_name(e, &tn("serial", &[])).unwrap_err().sqlstate.code(), "42704");
        let mut a = tn("integer", &[]);
        a.array_dims = 2;
        assert_eq!(resolve_type_name(e, &a).unwrap().oid, 1007);
    }

    #[test]
    fn parse_strings() {
        let e = builtin_env();
        assert_eq!(parse_type_string(e, "character varying(10)[]").unwrap(), TypeId::new(1015, 14));
        assert_eq!(parse_type_string(e, "timestamp(3) with time zone").unwrap(), TypeId::new(1184, 3));
        assert_eq!(parse_type_string(e, "  Double   Precision ").unwrap().oid, 701);
        assert_eq!(parse_type_string(e, "\"char\"").unwrap().oid, 18);
        assert_eq!(parse_type_string(e, "pg_catalog.int4").unwrap().oid, 23);
        assert_eq!(parse_type_string(e, "int4 array").unwrap().oid, 1007);
        assert_eq!(parse_type_string(e, "bit varying(5)").unwrap(), TypeId::new(1562, 5));
        assert_eq!(parse_type_string(e, "time with time zone").unwrap().oid, 1266);
        assert_eq!(
            parse_type_string(e, "interval year to month").unwrap(),
            TypeId::new(1186, ((ivf::YEAR | ivf::MONTH) << 16) | ivf::FULL_PRECISION)
        );
        assert_eq!(
            parse_type_string(e, "interval day to second(3)").unwrap(),
            TypeId::new(1186, ((ivf::DAY | ivf::HOUR | ivf::MINUTE | ivf::SECOND) << 16) | 3)
        );
        assert_eq!(parse_type_string(e, "interval").unwrap(), TypeId::new(1186, -1));
        assert_eq!(parse_type_string(e, "nosuchtype").unwrap_err().sqlstate.code(), "42704");
        assert_eq!(parse_type_string(e, "int4 int4").unwrap_err().sqlstate.code(), "42601");
        assert_eq!(parse_type_string(e, "").unwrap_err().sqlstate.code(), "42601");
    }
}
