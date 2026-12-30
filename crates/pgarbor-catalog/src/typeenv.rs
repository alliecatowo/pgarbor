//! `pgarbor_types::TypeEnv` for [`CatalogEnv`]: builtin types from the compiled-in registry plus
//! user types (enums, domains, table/view/composite rowtypes, and their array types) from the
//! snapshot; reg* name lookups. Lease CAT-05.
//!
//! The frozen `TypeEnv` trait returns `Option`, so the trait methods (implemented below, keep them)
//! delegate to the `Result`-returning inherent methods this lease implements and map `Err` to
//! `None` / `Err` as the trait allows. Builtin OIDs never reach the leased code
//! (`registry::lookup_type` answers them first).
//!
//! ## `user_type_info(oid)` — synthesize a `TypeInfo` exactly like PG's pg_type row
//! (oracle-verified shapes; see `contracts/reference/pg18/pg_type.csv` for builtin analogues such as
//! `pg_class` (83) / `_pg_class` (273)):
//! - **enum** (`TypeObj` Enum): name, namespace, len 4, byval true, typtype b'e', category b'E',
//!   preferred false, delim b',', relid 0, elem 0, array = obj.array_type, input `enum_in`, output
//!   `enum_out`, receive `enum_recv`, send `enum_send`, align b'i', storage b'p', basetype 0,
//!   typmod -1, ndims 0, collation 0.
//! - **domain**: typtype b'd'; category, len, byval, align, storage, delim, output and send copied
//!   from the BASE type's info (recursively resolved through `self.type_info(base)`); input
//!   `domain_in`, receive `domain_recv`; basetype = base.oid, typmod = base.typmod, ndims, collation =
//!   the domain's collation; array = obj.array_type; preferred false.
//!   (Oracle: `information_schema.sql_identifier` = len 64, byval f, category S, output `nameout`,
//!   send `namesend`, align c, storage p, basetype 19, collation 950.)
//! - **rowtype** of a relation: name = relname, namespace = rel namespace, len -1, byval false,
//!   typtype b'c', category b'C', relid = rel oid, elem 0, array = rel.array_type, input `record_in`,
//!   output `record_out`, receive `record_recv`, send `record_send`, align b'd', storage b'x',
//!   collation 0.
//! - **array** of any of the above: name = stored/canonical array name, len -1, byval false,
//!   typtype b'b', category b'A', delim b',', elem = element OID, array 0, input `array_in`,
//!   output `array_out`, receive `array_recv`, send `array_send`, align = b'd' if the element's align
//!   is b'd' else b'i', storage b'x', collation = element's collation.
//!   The `&'static str` routine names are string literals (`"enum_in"`, ...).
//! - Unknown OID → `Ok(None)`.
//!
//! ## `type_oid_by_name(schema, typname)` → `self.lookup_type(schema, typname)` (CAT-04).
//!
//! ## `enum_labels_of(oid)` → labels sorted by `sort_order` as `pgarbor_types::context::EnumLabel`;
//! `Ok(None)` if not an enum. `composite_fields_of(type_oid)`: the rowtype's relation columns in
//! attnum order as `CompositeField{name, type_id, dropped}` (builtin catalog rowtypes too: e.g.
//! type 83 `pg_class` → the 34 pg_class columns); `Ok(None)` if not a composite type.
//!
//! ## reg* (`reg_lookup_impl`, `reg_name_impl`), PG `utils/adt/regproc.c`
//! Input names are raw text as typed in the literal: `'public.t'::regclass`, `'"Mixed"'::regclass`.
//! Split with PG `stringToQualifiedNameList` rules (dots outside quotes separate, unquoted parts are
//! down-cased, quotes stripped; > 2 parts for objects in this database → 42601 / `improper
//! relation name (too many dotted names): a.b.c.d` (42601)). Then:
//! - `Class` → `lookup_class` (any pg_class kind); `Type` → `pgarbor_types::names::parse_type_string(self, s)`
//!   (handles `integer`, `character varying(10)[]`, `public.mood`); `Proc` → unique function by name
//!   (more than one → 42725 `more than one function named "<name>"`); `Procedure` → `name(type, ...)`
//!   parsed with type names through `parse_type_string`, exact IN-arg match; `Oper` → unique builtin
//!   operator by name (42725 `more than one operator named <name>`); `Operator` → `op(left,right)`
//!   with `NONE` for a missing side; `Namespace` → schema; `Role` → role; `Collation` → collation;
//!   `Config`, `Dictionary` → lookup of built-in text search objects in `pg_catalog`.
//! - `Ok(None)` when not found (the types crate raises the PG error).
//!
//! Output (`reg_name_impl`): `Class` → `quote_identifier(relname)`, schema-qualified when not
//! visible (`qualified_class_name`); `Type` → `pgarbor_types::names::format_type(self, oid, -1)`;
//! `Proc` → proname, qualified when not visible; `Procedure` → `name(argtype,argtype)` with
//! `format_type` names joined by `,` (no space, PG `format_procedure`); `Oper` → oprname;
//! `Operator` → `+(integer,integer)`; `Namespace`/`Role`/`Collation` → quoted name (collation
//! `"default"` is printed quoted as PG does). `Ok(None)` when the OID does not exist.
use pgarbor_types::tsearch::ConfigDef;
use crate::env::CatalogEnv;
use crate::model::{Column, RangeTypeDef, Relation, StoredCast, TypeDef, TypeObj};
use crate::snapshot::UserTypeRef;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_operator, builtin_proc};
use pgarbor_types::context::{CompositeField, EnumLabel, RegKind, RowTypeVersion, TypeEnv};
use pgarbor_types::names::{display_name, parse_type_string};
use pgarbor_types::range::{Canonical, RangeInfo};
use pgarbor_types::registry::{self, TypeInfo};
use pgarbor_types::text::collate::{TextCollation, TextOrder};
use pgarbor_types::text::encoding::{LATIN1, SQL_ASCII, UTF8};
use pgarbor_types::text::locale::{Ctype, DatabaseText};
use pgarbor_types::text::format::quote_identifier;
use std::borrow::Cow;
use std::sync::Arc;

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn trim_end_space(s: &str) -> &str {
    s.trim_end_matches(|c: char| c.is_ascii() && is_space(c as u8))
}

/// PG `SplitIdentifierString(s, '.')` + `stringToQualifiedNameList`: `None` = invalid syntax.
pub fn split_qualified(s: &str, encoding: i32) -> Option<Vec<String>> {
    let b = s.as_bytes();
    let n = b.len();
    let mut i = 0;
    let mut out: Vec<String> = Vec::new();
    while i < n && is_space(b[i]) {
        i += 1;
    }
    loop {
        if i >= n {
            return None;
        }
        let quoted = b[i] == b'"';
        let ident: String = if quoted {
            i += 1;
            let mut cur: Vec<u8> = Vec::new();
            loop {
                if i >= n {
                    return None;
                }
                if b[i] == b'"' {
                    if i + 1 < n && b[i + 1] == b'"' {
                        cur.push(b'"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                cur.push(b[i]);
                i += 1;
            }
            String::from_utf8(cur).ok()?
        } else {
            let start = i;
            while i < n && b[i] != b'.' && !is_space(b[i]) {
                i += 1;
            }
            pgarbor_types::text::encoding::clip_identifier(encoding, &s[start..i].to_ascii_lowercase()).to_string()
        };
        // `""` is an (empty) name; an unquoted part must have something in it.
        if ident.is_empty() && !quoted {
            return None;
        }
        out.push(ident);
        while i < n && is_space(b[i]) {
            i += 1;
        }
        if i >= n {
            return Some(out);
        }
        if b[i] != b'.' {
            return None;
        }
        i += 1;
        while i < n && is_space(b[i]) {
            i += 1;
        }
    }
}

fn invalid_name_syntax() -> PgError {
    PgError::new(SqlState::INVALID_NAME, "invalid name syntax")
}

pub(crate) fn parse_names(s: &str, encoding: i32) -> Result<Vec<String>> {
    split_qualified(s, encoding).ok_or_else(invalid_name_syntax)
}

fn too_many_dotted(names: &[String]) -> PgError {
    PgError::new(
        SqlState::SYNTAX_ERROR,
        format!("improper qualified name (too many dotted names): {}", names.join(".")),
    )
}

/// (schema, name) from a name list of length 1 or 2; longer lists are 42601.
fn schema_and_name(names: &[String]) -> Result<(Option<&str>, &str)> {
    match names.len() {
        1 => Ok((None, names[0].as_str())),
        2 => Ok((Some(names[0].as_str()), names[1].as_str())),
        3 => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cross-database references are not implemented: {}", names.join(".")),
        )),
        _ => Err(too_many_dotted(names)),
    }
}

fn bad_text_repr(msg: &str) -> PgError {
    PgError::new(SqlState(*b"22P02"), msg)
}

/// PG `parseNameAndArgTypes`: `name(type, type, ...)`; `None` entries are `NONE` (when allowed).
fn split_name_and_args(s: &str, allow_none: bool, encoding: i32) -> Result<(Vec<String>, Vec<Option<String>>)> {
    let b = s.as_bytes();
    let mut in_quote = false;
    let mut lp = None;
    for (i, &c) in b.iter().enumerate() {
        if c == b'"' {
            in_quote = !in_quote;
        } else if c == b'(' && !in_quote {
            lp = Some(i);
            break;
        }
    }
    let lp = lp.ok_or_else(|| bad_text_repr("expected a left parenthesis"))?;
    let names = parse_names(&s[..lp], encoding)?;
    let rest = trim_end_space(&s[lp + 1..]);
    let inner = match rest.strip_suffix(')') {
        Some(x) => x,
        None => return Err(bad_text_repr("expected a right parenthesis")),
    };
    let ib = inner.as_bytes();
    let mut args: Vec<Option<String>> = Vec::new();
    let mut i = 0;
    let mut had_comma = false;
    loop {
        while i < ib.len() && is_space(ib[i]) {
            i += 1;
        }
        if i >= ib.len() {
            if had_comma {
                return Err(bad_text_repr("expected a type name"));
            }
            break;
        }
        let start = i;
        let mut quote = false;
        let mut depth: i32 = 0;
        while i < ib.len() {
            let c = ib[i];
            if c == b'"' {
                quote = !quote;
            } else if c == b',' && !quote && depth == 0 {
                break;
            } else if !quote {
                match c {
                    b'(' | b'[' => depth += 1,
                    b')' | b']' => depth -= 1,
                    _ => {}
                }
            }
            i += 1;
        }
        if quote || depth != 0 {
            return Err(bad_text_repr("improper type name"));
        }
        let tn = trim_end_space(&inner[start..i]);
        if i < ib.len() && ib[i] == b',' {
            had_comma = true;
            i += 1;
        } else {
            had_comma = false;
        }
        if allow_none && tn.eq_ignore_ascii_case("none") {
            args.push(None);
        } else {
            args.push(Some(tn.to_string()));
        }
    }
    Ok((names, args))
}

fn rowtype_info(rel: &Relation) -> TypeInfo {
    TypeInfo {
        oid: rel.rowtype,
        name: Cow::Owned(rel.name.clone()),
        namespace: rel.namespace,
        len: -1,
        byval: false,
        typtype: b'c',
        category: b'C',
        preferred: false,
        delim: b',',
        relid: rel.oid,
        elem: 0,
        array: rel.array_type,
        input: "record_in",
        output: "record_out",
        receive: "record_recv",
        send: "record_send",
        align: b'd',
        storage: b'x',
        basetype: 0,
        typmod: -1,
        ndims: 0,
        collation: 0,
    }
}

fn array_info(oid: Oid, name: String, elem: &TypeInfo) -> TypeInfo {
    TypeInfo {
        oid,
        name: Cow::Owned(name),
        namespace: elem.namespace,
        len: -1,
        byval: false,
        typtype: b'b',
        category: b'A',
        preferred: false,
        delim: elem.delim,
        relid: 0,
        elem: elem.oid,
        array: 0,
        input: "array_in",
        output: "array_out",
        receive: "array_recv",
        send: "array_send",
        align: if elem.align == b'd' { b'd' } else { b'i' },
        storage: b'x',
        basetype: 0,
        typmod: -1,
        ndims: 0,
        collation: elem.collation,
    }
}

/// The fields shared by the type kinds that have no other type behind them, for a variable-length
/// type.
fn varlena_info(t: &TypeObj) -> TypeInfo {
    TypeInfo {
        oid: t.oid,
        name: Cow::Owned(t.name.clone()),
        namespace: t.namespace,
        len: -1,
        byval: false,
        typtype: b'b',
        category: b'U',
        preferred: false,
        delim: b',',
        relid: 0,
        elem: 0,
        array: t.array_type,
        input: "-",
        output: "-",
        receive: "-",
        send: "-",
        align: b'i',
        storage: b'x',
        basetype: 0,
        typmod: -1,
        ndims: 0,
        collation: 0,
    }
}

/// Name of the builtin I/O routine behind a base type's function (`-` = none).
fn io_name(symbol: &str) -> Result<&'static str> {
    if symbol.is_empty() {
        return Ok("-");
    }
    if let Some(name) = pgarbor_types::native_io::symbol_name(symbol) {
        return Ok(name);
    }
    if let Some(name) = pgarbor_types::contrib::io_name(symbol) {
        return Ok(name);
    }
    pgarbor_types::catalog_data::builtin_proc_by_symbol(symbol)
        .map(|p| p.name)
        .ok_or_else(|| PgError::corruption(format!("catalog is corrupt: unknown type I/O function \"{symbol}\"")))
}

fn composite_fields_from(rel: &Relation) -> Arc<[CompositeField]> {
    let mut cols: Vec<&Column> = rel.columns.iter().filter(|c| c.attnum > 0).collect();
    cols.sort_by_key(|c| c.attnum);
    let v: Vec<CompositeField> = cols
        .into_iter()
        .map(|c| CompositeField { name: c.name.clone(), type_id: c.type_id, dropped: c.dropped, collation: c.collation })
        .collect();
    v.into()
}

impl CatalogEnv {
    fn type_obj_info(&self, t: &TypeObj) -> Result<TypeInfo> {
        match &t.def {
            TypeDef::Enum { .. } => Ok(TypeInfo {
                oid: t.oid,
                name: Cow::Owned(t.name.clone()),
                namespace: t.namespace,
                len: 4,
                byval: true,
                typtype: b'e',
                category: b'E',
                preferred: false,
                delim: b',',
                relid: 0,
                elem: 0,
                array: t.array_type,
                input: "enum_in",
                output: "enum_out",
                receive: "enum_recv",
                send: "enum_send",
                align: b'i',
                storage: b'p',
                basetype: 0,
                typmod: -1,
                ndims: 0,
                collation: 0,
            }),
            TypeDef::Domain { base, collation, ndims, .. } => {
                let b = self
                    .type_info(base.oid)
                    .ok_or_else(|| crate::errors::cache_lookup_failed("type", base.oid))?;
                Ok(TypeInfo {
                    oid: t.oid,
                    name: Cow::Owned(t.name.clone()),
                    namespace: t.namespace,
                    len: b.len,
                    byval: b.byval,
                    typtype: b'd',
                    category: b.category,
                    preferred: false,
                    delim: b.delim,
                    relid: 0,
                    elem: 0,
                    array: t.array_type,
                    input: "domain_in",
                    output: b.output,
                    receive: "domain_recv",
                    send: b.send,
                    align: b.align,
                    storage: b.storage,
                    basetype: b.oid,
                    typmod: base.typmod,
                    ndims: *ndims,
                    collation: *collation,
                })
            }
            // PG `TypeShellMake`.
            TypeDef::Shell => Ok(TypeInfo {
                len: 4,
                byval: true,
                typtype: b'p',
                category: b'P',
                input: "shell_in",
                output: "shell_out",
                receive: "-",
                send: "-",
                align: b'i',
                storage: b'p',
                ..varlena_info(t)
            }),
            TypeDef::Base(b) => Ok(TypeInfo {
                len: b.len,
                byval: b.byval,
                typtype: b'b',
                category: b.category,
                preferred: b.preferred,
                delim: b.delim,
                elem: b.elem,
                input: io_name(&b.input_symbol)?,
                output: io_name(&b.output_symbol)?,
                receive: io_name(&b.receive_symbol)?,
                send: io_name(&b.send_symbol)?,
                align: b.align,
                storage: b.storage,
                collation: b.collation,
                ..varlena_info(t)
            }),
            TypeDef::Range(r) => Ok(TypeInfo {
                typtype: b'r',
                category: b'R',
                input: "range_in",
                output: "range_out",
                receive: "range_recv",
                send: "range_send",
                align: self.range_align(r.subtype)?,
                ..varlena_info(t)
            }),
            TypeDef::Multirange { range, .. } => {
                let of_range = self.range_def(*range).ok_or_else(|| crate::errors::cache_lookup_failed("range type", *range))?;
                Ok(TypeInfo {
                    typtype: b'm',
                    category: b'R',
                    input: "multirange_in",
                    output: "multirange_out",
                    receive: "multirange_recv",
                    send: "multirange_send",
                    align: self.range_align(of_range.subtype)?,
                    ..varlena_info(t)
                })
            }
        }
    }

    /// The user range type `oid`.
    pub(crate) fn range_def(&self, oid: Oid) -> Option<&RangeTypeDef> {
        match self.snapshot().type_obj(oid).map(|t| &t.def) {
            Some(TypeDef::Range(r)) => Some(r),
            _ => None,
        }
    }

    /// Alignment of a range over `subtype`: that of the bounds, at least int4's.
    fn range_align(&self, subtype: Oid) -> Result<u8> {
        let sub = self.type_info(subtype).ok_or_else(|| crate::errors::cache_lookup_failed("type", subtype))?;
        Ok(if sub.align == b'd' { b'd' } else { b'i' })
    }

    fn namespace_name_of(&self, oid: Oid) -> Option<String> {
        if let Some(n) = self.snapshot().namespace(oid) {
            return Some(n.name.clone());
        }
        crate::builtin::builtin_namespace(oid).map(|n| n.name.to_string())
    }

    fn role_name_of(&self, oid: Oid) -> Option<String> {
        if let Some(n) = self.snapshot().role_name(oid) {
            return Some(n.to_string());
        }
        crate::builtin::builtin_role(oid).map(|r| r.name.to_string())
    }

    /// Routine identity: (name, namespace, IN argument types).
    fn routine_identity(&self, oid: Oid) -> Option<(String, Oid, Vec<Oid>)> {
        if let Some(p) = builtin_proc(oid) {
            return Some((p.name.to_string(), p.namespace, p.arg_types.to_vec()));
        }
        self.snapshot().function(oid).map(|f| (f.name.clone(), f.namespace, f.in_arg_types()))
    }

    pub(crate) fn qualified_if_invisible(&self, namespace: Oid, name: &str, visible: bool) -> Result<String> {
        let q = quote_identifier(name)?;
        if visible {
            return Ok(q);
        }
        match self.namespace_name_of(namespace) {
            Some(n) => Ok(format!("{}.{}", quote_identifier(&n)?, q)),
            None => Ok(q),
        }
    }

    /// `TypeInfo` of a USER type OID (module docs). Builtins are not passed here.
    // CONTRACT
    pub fn user_type_info(&self, oid: Oid) -> Result<Option<TypeInfo>> {
        let snap = self.snapshot();
        let Some(r) = snap.user_type(oid) else {
            return Ok(None);
        };
        match r {
            UserTypeRef::Type(o) => match snap.type_obj(o) {
                Some(t) => Ok(Some(self.type_obj_info(t)?)),
                None => Ok(None),
            },
            UserTypeRef::TypeArray(elem) => {
                let Some(t) = snap.type_obj(elem) else {
                    return Ok(None);
                };
                let ei = self.type_obj_info(t)?;
                let name = t.array_type_name.clone().unwrap_or_else(|| crate::naming::array_type_name(&t.name));
                Ok(Some(array_info(oid, name, &ei)))
            }
            UserTypeRef::RowType(relid) => Ok(snap.relation(relid).map(rowtype_info)),
            UserTypeRef::RowTypeArray(relid) => {
                let Some(rel) = snap.relation(relid) else {
                    return Ok(None);
                };
                let ei = rowtype_info(rel);
                let name = rel.array_type_name.clone().unwrap_or_else(|| crate::naming::array_type_name(&rel.name));
                Ok(Some(array_info(oid, name, &ei)))
            }
        }
    }

    /// Enum labels in sort order, or None if `oid` is not a (user) enum.
    // CONTRACT
    pub fn enum_labels_of(&self, oid: Oid) -> Result<Option<Arc<[EnumLabel]>>> {
        let Some(t) = self.snapshot().type_obj(oid) else {
            return Ok(None);
        };
        match &t.def {
            TypeDef::Enum { labels } => {
                let mut v: Vec<EnumLabel> = labels
                    .iter()
                    .map(|l| EnumLabel { oid: l.oid, label: l.label.clone(), sort_order: l.sort_order })
                    .collect();
                v.sort_by(|a, b| a.sort_order.total_cmp(&b.sort_order));
                Ok(Some(v.into()))
            }
            _ => Ok(None),
        }
    }

    /// Fields of a composite type (user or builtin rowtype), or None.
    // CONTRACT
    pub fn composite_fields_of(&self, type_oid: Oid) -> Result<Option<Arc<[CompositeField]>>> {
        if let Some(UserTypeRef::RowType(relid)) = self.snapshot().user_type(type_oid) {
            return Ok(self.snapshot().relation(relid).map(composite_fields_from));
        }
        if let Some(rel) = crate::builtin::builtin_relations().iter().find(|r| r.rowtype == type_oid) {
            return Ok(Some(composite_fields_from(rel)));
        }
        Ok(None)
    }

    /// Schema and name of a name list (PG `DeconstructQualifiedName`). A database in front must be the
    /// current one (0A000); four parts and more are 42601.
    pub(crate) fn schema_and_name<'n>(&self, names: &'n [String]) -> Result<(Option<&'n str>, &'n str)> {
        self.split_name(names, "qualified")
    }

    /// As [`Self::schema_and_name`] for a relation (PG `makeRangeVarFromNameList`, `RangeVarGetRelid`), which
    /// words the errors its own way.
    pub(crate) fn relation_name<'n>(&self, names: &'n [String]) -> Result<(Option<&'n str>, &'n str)> {
        self.split_name(names, "relation")
    }

    fn split_name<'n>(&self, names: &'n [String], what: &str) -> Result<(Option<&'n str>, &'n str)> {
        match names {
            [name] => Ok((None, name)),
            [schema, name] => Ok((Some(schema), name)),
            [database, schema, name] => {
                if self.snapshot().database(self.database()).is_some_and(|d| d.name == *database) {
                    return Ok((Some(schema), name));
                }
                let quote = if what == "relation" { "\"" } else { "" };
                Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cross-database references are not implemented: {quote}{}{quote}", names.join(".")),
                ))
            }
            _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("improper {what} name (too many dotted names): {}", names.join(".")))),
        }
    }
}

#[path = "typeenv_reg.rs"]
mod typeenv_reg;
