//! CREATE SCHEMA / SEQUENCE / TYPE / DOMAIN / ROLE / DATABASE (SQL-35). PG references:
//! `schemacmds.c` (`CreateSchemaCommand`), `sequence.c` (`DefineSequence`, `init_params`),
//! `typecmds.c` (`DefineEnum`, `DefineCompositeType`, `DefineDomain`), `user.c` (`CreateRole`),
//! `dbcommands.c` (`createdb`), `gram.y`.
//!
//! * [`bind_create_schema`] -> `BoundStatement::CreateSchema { name, owner, if_not_exists }`; `CREATE
//!   SCHEMA s AUTHORIZATION r` (owner resolved by `env.role_oid`, default current user; name defaults to the
//!   role name when only AUTHORIZATION given); schema elements in the same statement (`CREATE SCHEMA s
//!   CREATE TABLE ...`): 0A000. `IF NOT EXISTS` + elements: 42601. Names starting with `pg_`: 42939
//!   `unacceptable schema name "pg_x"` DETAIL `The prefix "pg_" is reserved for system schemas.`
//! * [`bind_create_sequence`] -> `CreateSequence(Box<CreateSequenceSpec>)`: options `AS type`
//!   (smallint/integer/bigint else 22023? `sequence type must be smallint, integer, or bigint`), `INCREMENT [BY] n`
//!   (!= 0), `MINVALUE n|NO MINVALUE`, `MAXVALUE n|NO MAXVALUE`, `START [WITH] n`, `CACHE n` (>= 1),
//!   `[NO] CYCLE`, `OWNED BY t.c|NONE`; defaults by sign of increment and type; all range validations with
//!   the PG messages (22023 `MINVALUE (x) must be less than MAXVALUE (y)`, `START value (x) cannot be
//!   less than MINVALUE (y)`, `START value (x) cannot be greater than MAXVALUE (y)`, `CACHE (x) must be
//!   greater than zero`, `INCREMENT must not be zero`, `MAXVALUE (x) is out of range for sequence data
//!   type integer`). Numbers parsed as i128 text then range-checked (values beyond i64: 22003 `value "99999999999999999999" is out of
//!   range for type bigint`, oracle). `TEMP`: 0A000. `SequenceOptions`/`SeqBound` structures
//!   are in `ddl::spec`. Shared with identity columns via [`bind_sequence_options`].
//! * [`bind_create_type`] (`Statement::CreateType { name, representation }`): `AS ENUM ('a','b')` ->
//!   `CreateEnum(CreateEnumSpec)` (duplicate label 42710 `enum label "a" already exists`? at create:
//!   `22023`? check `DefineEnum`; label longer than 63 bytes 42622 `invalid enum label "x"` DETAIL `Labels
//!   must be 63 bytes or less.`; zero labels allowed), `AS (a int, b text)` -> `CreateComposite`
//!   (attribute names unique 42701; types resolved), range/base/shell types 0A000.
//! * [`bind_create_domain`] -> `CreateDomain(Box<CreateDomainSpec>)`: `AS base [COLLATE c] [DEFAULT e]
//!   [NOT NULL|NULL] [CONSTRAINT n CHECK (expr)]...`; CHECK expressions are written in terms of `VALUE`
//!   (bind with a synthetic one-column scope `VALUE` of the base type; stored canonical text uses
//!   `VALUE`); `base` may be an array/enum/domain; `NOT VALID` on CHECK allowed at creation? (PG: only via
//!   ALTER).
//! * [`bind_create_role`] (`CreateRole` and `CreateUser`, `CREATE USER` implies LOGIN): options
//!   `SUPERUSER|NOSUPERUSER, CREATEDB, CREATEROLE, INHERIT, LOGIN, REPLICATION, BYPASSRLS, CONNECTION
//!   LIMIT n, [ENCRYPTED] PASSWORD 'p'|NULL, VALID UNTIL 'ts', IN ROLE a,b, ROLE m, ADMIN a, SYSID
//!   (ignored), USER (member list)`; role names via `env.role_oid` (42704); reserved name prefix `pg_`:
//!   42939 `role name "pg_x" is reserved` DETAIL `Role names starting with "pg_" are reserved.`
//!   `password` is stored as given here; hashing (SCRAM) is the executor's.
//! * [`bind_create_database_options`] (`CREATE DATABASE`, PG grammar): option names and values;
//!   catalog checks are the executor's -> `CreateDatabase(BoundCreateDatabase)`.
//!   Only UTF8 encoding is accepted (22023 `new encoding (LATIN1) is incompatible with ...` otherwise).
//!   Cannot run inside a transaction block (25001 `CREATE DATABASE cannot run inside a transaction
//!   block`) — that check belongs to the session layer, not here.
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, CreateCompositeSpec, CreateDomainSpec, CreateEnumSpec, CreateRoleSpec, CreateSequenceSpec,
    DomainConstraintSpec, SeqBound, SequenceOptions,
};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::Persistence;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_catalog::StoredExpr;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{oids, Datum, TypeId};
use sqlparser::ast::{
    Expr, Ident, ObjectName, ObjectNamePart, SchemaName, SequenceOptions as AstSequenceOption, Statement,
    TableConstraint, UnaryOperator, UserDefinedTypeRepresentation, Value,
};

use crate::parser::{DOMAIN_NOT_NULL_MARKER, DOMAIN_NULL_MARKER};

use super::context::{Binder, ExprCtx};
use super::stored;
use super::types;
use crate::diag;
use crate::extra_stmt::{DatabaseOption, DatabaseOptionValue, RoleOptionAst, RoleOptionItem, RoleStmtKind, SequenceOptionAst};
use crate::ir::{AlterAction, BoundCreateDatabase, BoundStatement};

/// Column names that PG rejects in a composite type (`SystemAttributeByName`).
const SYSTEM_COLUMN_NAMES: [&str; 6] = ["ctid", "xmin", "cmin", "xmax", "cmax", "tableoid"];

/// Position of the first identifier of an object name (error caret).
fn obj_pos(b: &Binder, name: &ObjectName) -> Option<u32> {
    match name.0.first() {
        Some(ObjectNamePart::Identifier(id)) => b.pos_span(id.span),
        _ => None,
    }
}

/// Position of the first token after the `AS` keyword that starts at character position `as_pos`.
fn token_after_as(b: &Binder, as_pos: u32) -> Option<u32> {
    let text = b.src.text();
    let (at, _) = text.char_indices().nth(usize::try_from(as_pos).ok()?.checked_sub(1)?)?;
    let rest = text.get(at + 2..)?;
    Some(b.src.pos_of_byte(at + 2 + (rest.len() - rest.trim_start().len())))
}

/// Position of the base type of `CREATE DOMAIN name [AS] type ...`: the first token after the domain
/// name and an optional `AS` (PG's `typeName->location`). `None` when the name has no source span.
fn domain_type_pos(b: &Binder, name: &ObjectName) -> Option<u32> {
    let Some(ObjectNamePart::Identifier(last)) = name.0.last() else {
        return None;
    };
    let bytes = b.src.text().as_bytes();
    let skip_blanks = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    let mut i = skip_blanks(b.src.byte_offset(last.span.end)?);
    if bytes.get(i..i + 2).is_some_and(|w| w.eq_ignore_ascii_case(b"AS")) && bytes.get(i + 2).is_some_and(u8::is_ascii_whitespace) {
        i = skip_blanks(i + 2);
    }
    Some(b.src.pos_of_byte(i))
}

/// `Binder::pos` of an expression, falling back to `fallback`.
fn expr_pos(b: &Binder, e: &Expr, fallback: Option<u32>) -> Option<u32> {
    b.pos(e).or(fallback)
}

/// Syntax error at an expression (`syntax error at or near "<text>"`).
fn syntax_at_expr(b: &Binder, e: &Expr, fallback: Option<u32>) -> PgError {
    diag::syntax_error_near(&e.to_string(), expr_pos(b, e, fallback))
}

/// A construct PGArbor does not implement (0A000).
fn unsupported(what: &str, pos: Option<u32>) -> PgError {
    let mut e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} is not supported by PGArbor yet"));
    e.position = pos;
    e
}

/// 42601 `conflicting or redundant options` (PG `errorConflictingDefElem`).
fn conflicting_options(pos: Option<u32>) -> PgError {
    diag::syntax("conflicting or redundant options", pos)
}

/// Schema-qualified object name -> (schema, name, position). A catalog part that is not the
/// connected database is 0A000 (cross-database reference).
fn target_name(b: &mut Binder, name: &ObjectName) -> Result<(Option<String>, String, Option<u32>)> {
    let q = b.qual(name)?;
    if let Some(cat) = &q.catalog
        && *cat != b.ctx.session.database {
            let full = format!("{}.{}.{}", cat, q.schema.as_deref().unwrap_or(""), q.name);
            return Err(diag::cross_database_relation(&full, q.pos));
        }
    Ok((q.schema, q.name, q.pos))
}

/// An unqualified name that must be a single identifier (schema, role, database names).
fn single_name(b: &mut Binder, name: &ObjectName) -> Result<String> {
    let q = b.qual(name)?;
    if q.catalog.is_some() || q.schema.is_some() {
        let dot = match name.0.first() {
            Some(sqlparser::ast::ObjectNamePart::Identifier(id)) => super::ddl_index::dot_position(b, id),
            _ => None,
        };
        return Err(diag::syntax_error_near(".", dot.or(q.pos)));
    }
    Ok(q.name)
}

/// Target namespace of CREATE for `name` (search path / explicit schema), with the position attached.
fn creation_namespace(b: &Binder, schema: Option<&str>, name: &str, pos: Option<u32>) -> Result<Oid> {
    let env = b.env;
    env.creation_namespace_for(schema, name).map_err(|e| diag::with_position(e, pos))
}

/// Role OID of an identifier (42704 `role "x" does not exist`).
fn role_oid(b: &mut Binder, id: &Ident) -> Result<Oid> {
    let name = b.ident(id);
    let env = b.env;
    env.role_oid(&name)
}

/// Role named in a CREATE ROLE membership clause. The new role's own name is not an existing role
/// yet; PostgreSQL still resolves it to the role being created, so it is passed as InvalidOid (0)
/// and `create_role` substitutes the new OID (which then fails as self-membership, 0LP01).
fn new_role_or_oid(b: &mut Binder, id: &Ident, own_name: &str) -> Result<Oid> {
    if b.ident(id) == own_name {
        return Ok(0);
    }
    role_oid(b, id)
}

/// An integer literal with its sign folded in (`-5` is `UnaryOp(Minus, 5)`), if the expression is one.
fn signed_number(e: &Expr) -> Option<(bool, &str)> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(s, _) => Some(match s.strip_prefix('-') { Some(digits) => (true, digits), None => (false, s.strip_prefix('+').unwrap_or(s.as_str())) }),
            _ => None,
        },
        Expr::UnaryOp { op: UnaryOperator::Minus, expr, .. } => signed_number(expr).map(|(neg, s)| (!neg, s)),
        Expr::UnaryOp { op: UnaryOperator::Plus, expr, .. } => signed_number(expr),
        Expr::Nested(inner) => signed_number(inner),
        _ => None,
    }
}

/// PG `defGetInt64` on a number token: digits only (22P02 otherwise), range of bigint (22003).
fn int_from_text(neg: bool, text: &str, pos: Option<u32>) -> Result<i64> {
    let shown = if neg { format!("-{text}") } else { text.to_string() };
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        let e = PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type bigint: \"{shown}\""));
        return Err(diag::with_position(e, pos));
    }
    let range_err = || {
        diag::with_position(
            PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{shown}\" is out of range for type bigint")),
            pos,
        )
    };
    let magnitude: i128 = match text.parse::<i128>() {
        Ok(v) => v,
        Err(_) => return Err(range_err()),
    };
    let value = if neg { -magnitude } else { magnitude };
    match i64::try_from(value) {
        Ok(v) => Ok(v),
        Err(_) => Err(range_err()),
    }
}

/// An integer-valued option (PG `NumericOnly`): number literal -> i64, anything else is a syntax error.
fn seq_int(b: &Binder, e: &Expr, pos: Option<u32>) -> Result<i64> {
    match signed_number(e) {
        Some((neg, text)) => int_from_text(neg, text, expr_pos(b, e, pos)),
        None => Err(syntax_at_expr(b, e, pos)),
    }
}

/// Sequence type range (PG `init_params` maxima), `None` for a non-sequence type.
fn seq_type_range(type_oid: Oid) -> Option<(i64, i64)> {
    match type_oid {
        oids::INT2 => Some((i16::MIN as i64, i16::MAX as i64)),
        oids::INT4 => Some((i32::MIN as i64, i32::MAX as i64)),
        oids::INT8 => Some((i64::MIN, i64::MAX)),
        _ => None,
    }
}

/// `format_type` name used in the sequence range messages.
fn seq_type_name(type_oid: Oid) -> &'static str {
    match type_oid {
        oids::INT2 => "smallint",
        oids::INT4 => "integer",
        _ => "bigint",
    }
}

/// Default MAXVALUE of a new sequence (PG `init_params`): ascending uses the type maximum, descending -1.
fn default_max(increment: i64, type_max: i64) -> i64 {
    if increment > 0 {
        type_max
    } else {
        -1
    }
}

/// Default MINVALUE of a new sequence (PG `init_params`): ascending 1, descending the type minimum.
fn default_min(increment: i64, type_min: i64) -> i64 {
    if increment < 0 {
        type_min
    } else {
        1
    }
}

/// `OWNED BY NONE`: the bare keyword NONE (an unquoted identifier spelled NONE).
fn is_none_name(name: &ObjectName) -> bool {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => id.quote_style.is_none() && id.value == "NONE",
        _ => false,
    }
}

/// `OWNED BY table.column` -> (table OID, attnum). `OWNED BY NONE` -> `None`. Relation kinds other than
/// tables/views are passed through with attnum 0: the catalog reports PG's 42809 for them.
fn bind_owned_by(b: &mut Binder, name: &ObjectName) -> Result<Option<(Oid, i16)>> {
    let pos = obj_pos(b, name);
    if is_none_name(name) {
        return Ok(None);
    }
    // PG `process_owned_by` raises these without a parse position (no `parser_errposition`).
    if name.0.len() < 2 {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "invalid OWNED BY option")
            .with_hint("Specify OWNED BY table.column or OWNED BY NONE."));
    }
    let column = match &name.0[name.0.len() - 1] {
        ObjectNamePart::Identifier(id) => b.ident(id),
        ObjectNamePart::Function(_) => return Err(diag::syntax("syntax error", pos)),
    };
    let table_name = ObjectName(name.0[..name.0.len() - 1].to_vec());
    // The table is looked up like `RangeVarGetRelid` (no position on 42P01), and so is its column.
    let (schema, table, _) = target_name(b, &table_name)?;
    let env = b.env;
    let class = env
        .lookup_class(schema.as_deref(), &table)?
        .ok_or_else(|| env.missing_relation(schema.as_deref(), &table))?;
    match class {
        ClassRef::Relation(oid) => {
            let rel = env
                .snapshot()
                .relation(oid)
                .ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            match rel.columns.iter().find(|c| !c.dropped && c.name == column) {
                Some(col) => Ok(Some((oid, col.attnum))),
                None => Err(diag::column_of_relation_missing(&column, &table, None)),
            }
        }
        other => Ok(Some((other.oid(), 0))),
    }
}

/// `Statement::CreateSchema`.
pub fn bind_create_schema(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::CreateSchema { schema_name, or_replace, if_not_exists, with, options, default_collate_spec, clone } =
        stmt
    else {
        return Err(PgError::internal("binder: bind_create_schema called for another statement"));
    };
    if *or_replace {
        return Err(diag::syntax("syntax error at or near \"OR\"", None));
    }
    if with.is_some() || options.is_some() || default_collate_spec.is_some() || clone.is_some() {
        return Err(unsupported("CREATE SCHEMA with options, collation or clone", None));
    }
    let env = b.env;
    // `CREATE SCHEMA AUTHORIZATION r` names the schema after the role.
    let (name, owner) = match schema_name {
        SchemaName::Simple(n) => (single_name(b, n)?, env.current_user()),
        SchemaName::UnnamedAuthorization(auth) => {
            // CURRENT_USER / CURRENT_ROLE / SESSION_USER are role specifications, not role names.
            let special = if auth.quote_style.is_none() {
                match auth.value.to_ascii_lowercase().as_str() {
                    "current_user" | "current_role" => Some(env.current_user()),
                    "session_user" => Some(env.session_user()),
                    _ => None,
                }
            } else {
                None
            };
            match special {
                Some(owner) => {
                    let role = env
                        .snapshot()
                        .role_name(owner)
                        .map(|n| n.to_string())
                        .or_else(|| pgarbor_catalog::builtin::builtin_role(owner).map(|r| r.name.to_string()))
                        .ok_or_else(|| PgError::internal("role of the session not found"))?;
                    (role, owner)
                }
                None => {
                    let role = b.ident(auth);
                    let owner = env.role_oid(&role)?;
                    (role, owner)
                }
            }
        }
        SchemaName::NamedAuthorization(n, auth) => {
            let name = single_name(b, n)?;
            let owner = match auth.value.to_ascii_lowercase().as_str() {
                "current_user" | "current_role" if auth.quote_style.is_none() => env.current_user(),
                "session_user" if auth.quote_style.is_none() => env.session_user(),
                _ => role_oid(b, auth)?,
            };
            (name, owner)
        }
    };
    if name.starts_with("pg_") {
        return Err(errors::reserved_schema_name(&name));
    }
    let elements = std::mem::take(&mut b.schema_elements);
    Ok(BoundStatement::CreateSchema { name, owner, if_not_exists: *if_not_exists, elements })
}

/// Positions of the options of `CREATE SEQUENCE name <options>`, in written order (PG's `DefElem`
/// locations, used by `errorConflictingDefElem`). Empty when the statement text cannot be lexed.
fn seq_option_starts(b: &Binder, name: &ObjectName) -> Vec<Option<u32>> {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::{Token, Tokenizer};
    let Some(ObjectNamePart::Identifier(last)) = name.0.last() else {
        return Vec::new();
    };
    let dialect = PostgreSqlDialect {};
    let Ok(toks) = Tokenizer::new(&dialect, b.src.text()).tokenize_with_location() else {
        return Vec::new();
    };
    let after = (last.span.end.line, last.span.end.column);
    let mut out: Vec<Option<u32>> = Vec::new();
    let mut prev: Option<String> = None;
    let mut depth = 0i32;
    // 0 = not in an OWNED BY name, 1 = expecting a name part, 2 = after a name part.
    let mut owned = 0u8;
    for t in toks.iter().filter(|t| (t.span.start.line, t.span.start.column) >= after) {
        match &t.token {
            Token::Whitespace(_) => continue,
            Token::SemiColon if depth == 0 => break,
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        if owned == 2 {
            if matches!(t.token, Token::Period) {
                owned = 1;
                prev = None;
                continue;
            }
            owned = 0;
        }
        if let Token::Word(w) = &t.token {
            if owned == 1 {
                owned = 2;
                prev = None;
                continue;
            }
            if depth == 0 && w.quote_style.is_none() {
                let up = w.value.to_ascii_uppercase();
                let after_no = prev.as_deref() == Some("NO") && matches!(up.as_str(), "CYCLE" | "MINVALUE" | "MAXVALUE");
                if up == "BY" && prev.as_deref() == Some("OWNED") {
                    owned = 1;
                } else if !after_no
                    && matches!(
                        up.as_str(),
                        "AS" | "CACHE" | "CYCLE" | "NO" | "INCREMENT" | "MAXVALUE" | "MINVALUE" | "OWNED" | "START" | "RESTART"
                            | "LOGGED" | "UNLOGGED" | "SEQUENCE"
                    )
                {
                    out.push(b.pos_span(t.span));
                }
                prev = Some(up);
                continue;
            }
        }
        prev = None;
    }
    out
}

/// `ExtraStatement::CreateSequence` (PG `DefineSequence` + `init_params`). The options arrive in the
/// order written; PG accepts any order, and a repeated option is 42601 `conflicting or redundant
/// options`.
pub fn bind_create_sequence(
    b: &mut Binder,
    temporary: bool,
    unlogged: bool,
    if_not_exists: bool,
    name: &ObjectName,
    options: &[SequenceOptionAst],
) -> Result<BoundStatement> {
    let pos = obj_pos(b, name);
    let (schema, seq_name, _qpos) = target_name(b, name)?;
    let written = if temporary {
        Persistence::Temp
    } else if unlogged {
        Persistence::Unlogged
    } else {
        Persistence::Permanent
    };
    let (namespace, persistence) = b.env.relation_creation_target(schema.as_deref(), &seq_name, written)?;
    // The option loop of `init_params`: conflicts and the two options CREATE rejects, in written order.
    let starts = seq_option_starts(b, name);
    let mut seen: Vec<&'static str> = Vec::new();
    let mut note = |key: &'static str, opos: Option<u32>| -> Result<()> {
        if seen.contains(&key) {
            return Err(conflicting_options(opos));
        }
        seen.push(key);
        Ok(())
    };
    let mut data_type = None;
    let mut owned_by: Option<&Option<ObjectName>> = None;
    let mut ast: Vec<AstSequenceOption> = Vec::with_capacity(options.len());
    for (idx, o) in options.iter().enumerate() {
        let opos = starts.get(idx).copied().flatten().or(pos);
        match o {
            SequenceOptionAst::As(dt) => {
                note("as", opos)?;
                data_type = Some((dt, starts.get(idx).copied().flatten()));
            }
            SequenceOptionAst::IncrementBy(t) => {
                note("increment", opos)?;
                ast.push(AstSequenceOption::IncrementBy(number_expr(t), true));
            }
            SequenceOptionAst::MinValue(v) => {
                note("minvalue", opos)?;
                ast.push(AstSequenceOption::MinValue(v.as_deref().map(number_expr)));
            }
            SequenceOptionAst::MaxValue(v) => {
                note("maxvalue", opos)?;
                ast.push(AstSequenceOption::MaxValue(v.as_deref().map(number_expr)));
            }
            SequenceOptionAst::StartWith(t) => {
                note("start", opos)?;
                ast.push(AstSequenceOption::StartWith(number_expr(t), true));
            }
            // `RESTART` is accepted and has no effect on a new sequence.
            SequenceOptionAst::Restart(_) => note("restart", opos)?,
            SequenceOptionAst::Cache(t) => {
                note("cache", opos)?;
                ast.push(AstSequenceOption::Cache(number_expr(t)));
            }
            SequenceOptionAst::Cycle(c) => {
                note("cycle", opos)?;
                ast.push(AstSequenceOption::Cycle(*c));
            }
            SequenceOptionAst::OwnedBy(v) => {
                note("owned_by", opos)?;
                owned_by = Some(v);
            }
            SequenceOptionAst::Logged(l) => {
                let word = if *l { "logged" } else { "unlogged" };
                return Err(PgError::internal(format!("option \"{word}\" not recognized")));
            }
            SequenceOptionAst::SequenceName => {
                return Err(diag::syntax("invalid sequence option SEQUENCE NAME", pos));
            }
        }
    }
    // `AS type` picks the sequence type; without it the type is bigint (PG `init_params`).
    let as_type = match data_type {
        None => oids::INT8,
        Some((dt, as_pos)) => {
            // PG places an error about the type at the type name, the token after `AS`.
            let type_pos = as_pos.and_then(|p| token_after_as(b, p)).or(pos);
            let resolved = types::resolve_data_type(b, dt, type_pos)?;
            if seq_type_range(resolved.id.oid).is_none() {
                return Err(errors::sequence_bad_type());
            }
            resolved.id.oid
        }
    };
    let bound = bind_sequence_options(b, &ast, as_type, None)?;
    let owned = match owned_by {
        Some(Some(n)) => bind_owned_by(b, n)?,
        _ => None,
    };
    let owner = b.env.current_user();
    let spec = CreateSequenceSpec {
        namespace,
        name: seq_name,
        owner,
        persistence,
        options: bound,
        owned_by: owned,
        if_not_exists,
    };
    Ok(BoundStatement::CreateSequence(Box::new(spec)))
}

/// A numeric option value kept as text (`-5`, `+3`, `99999999999999999999`) as an expression, so the
/// shared option binder range-checks it like a parsed literal.
pub(super) fn number_expr(text: &str) -> Expr {
    Expr::Value(sqlparser::ast::ValueWithSpan {
        value: Value::Number(text.to_string(), false),
        span: sqlparser::tokenizer::Span::empty(),
    })
}

/// Resolve sequence option lists (CREATE SEQUENCE, identity columns) into `SequenceOptions`,
/// applying type-dependent defaults and the range validations (module docs). `data_type` is the
/// column/sequence type oid (int2/int4/int8).
///
/// The result is fully specified (PG `init_params` for a new sequence): `type_oid`, `increment`,
/// `minvalue`, `maxvalue`, `start`, `cache` and `cycle` are all `Some`, with absent clauses replaced
/// by their defaults. Callers that resolve an existing sequence (ALTER) must not use this function.
pub fn bind_sequence_options(b: &mut Binder, options: &[AstSequenceOption], data_type: Oid, pos: Option<u32>) -> Result<SequenceOptions> {
    let Some((type_min, type_max)) = seq_type_range(data_type) else {
        return Err(diag::with_position(errors::sequence_bad_type(), pos));
    };
    let type_name = seq_type_name(data_type);
    let mut increment: Option<i64> = None;
    let mut min_opt: Option<SeqBound> = None;
    let mut max_opt: Option<SeqBound> = None;
    let mut start: Option<i64> = None;
    let mut cache: Option<i64> = None;
    let mut cycle: Option<bool> = None;

    for opt in options {
        match opt {
            AstSequenceOption::IncrementBy(e, _) => {
                if increment.is_some() {
                    return Err(conflicting_options(pos));
                }
                let v = seq_int(b, e, pos)?;
                if v == 0 {
                    return Err(errors::sequence_increment_zero());
                }
                increment = Some(v);
            }
            AstSequenceOption::MinValue(v) => {
                if min_opt.is_some() {
                    return Err(conflicting_options(pos));
                }
                min_opt = Some(match v {
                    Some(e) => SeqBound::Value(seq_int(b, e, pos)?),
                    None => SeqBound::Default,
                });
            }
            AstSequenceOption::MaxValue(v) => {
                if max_opt.is_some() {
                    return Err(conflicting_options(pos));
                }
                max_opt = Some(match v {
                    Some(e) => SeqBound::Value(seq_int(b, e, pos)?),
                    None => SeqBound::Default,
                });
            }
            AstSequenceOption::StartWith(e, _) => {
                if start.is_some() {
                    return Err(conflicting_options(pos));
                }
                start = Some(seq_int(b, e, pos)?);
            }
            AstSequenceOption::Cache(e) => {
                if cache.is_some() {
                    return Err(conflicting_options(pos));
                }
                cache = Some(seq_int(b, e, pos)?);
            }
            AstSequenceOption::Cycle(v) => {
                if cycle.is_some() {
                    return Err(conflicting_options(pos));
                }
                cycle = Some(*v);
            }
        }
    }

    let inc = increment.unwrap_or(1);
    // PG checks MAXVALUE before MINVALUE, then MINVALUE < MAXVALUE, then START, then CACHE.
    let max = match max_opt {
        Some(SeqBound::Value(v)) => v,
        _ => default_max(inc, type_max),
    };
    if max < type_min || max > type_max {
        return Err(errors::sequence_bound_out_of_range("MAXVALUE", max, type_name));
    }
    let min = match min_opt {
        Some(SeqBound::Value(v)) => v,
        _ => default_min(inc, type_min),
    };
    if min < type_min || min > type_max {
        return Err(errors::sequence_bound_out_of_range("MINVALUE", min, type_name));
    }
    if min >= max {
        return Err(errors::sequence_min_not_less_than_max(min, max));
    }
    let start_value = match start {
        Some(v) => v,
        None => {
            if inc > 0 {
                min
            } else {
                max
            }
        }
    };
    if start_value < min {
        return Err(errors::sequence_start_below_min(start_value, min));
    }
    if start_value > max {
        return Err(errors::sequence_start_above_max(start_value, max));
    }
    let cache_value = cache.unwrap_or(1);
    if cache_value < 1 {
        return Err(errors::sequence_cache_not_positive(cache_value));
    }

    Ok(SequenceOptions {
        type_oid: Some(data_type),
        increment: Some(inc),
        minvalue: Some(SeqBound::Value(min)),
        maxvalue: Some(SeqBound::Value(max)),
        start: Some(start_value),
        restart: None,
        cache: Some(cache_value),
        cycle: Some(cycle.unwrap_or(false)),
        logged: None,
    })
}


#[path = "ddl_objects_more.rs"]
mod ddl_objects_more;
pub use self::ddl_objects_more::{
    bind_create_database, bind_create_database_options, bind_create_domain, bind_create_role, bind_create_type,
};
pub(super) use self::ddl_objects_more::bind_alter_database_options;

#[cfg(test)]
#[path = "ddl_objects_tests.rs"]
mod tests;
