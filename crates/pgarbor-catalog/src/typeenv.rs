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
        let ident: String;
        let quoted = b[i] == b'"';
        if quoted {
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
            ident = String::from_utf8(cur).ok()?;
        } else {
            let start = i;
            while i < n && b[i] != b'.' && !is_space(b[i]) {
                i += 1;
            }
            ident = pgarbor_types::text::encoding::clip_identifier(encoding, &s[start..i].to_ascii_lowercase()).to_string();
        }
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

    /// reg* input lookup (module docs).
    // CONTRACT
    pub fn reg_lookup_impl(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> {
        match kind {
            RegKind::Class => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, rel) = match names.len() {
                    1 | 2 => schema_and_name(&names)?,
                    3 => {
                        let db = self.snapshot().database(self.database()).map(|d| d.name.as_str());
                        if db == Some(names[0].as_str()) {
                            (Some(names[1].as_str()), names[2].as_str())
                        } else {
                            let message = format!("cross-database references are not implemented: \"{}\"", names.join("."));
                            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message));
                        }
                    }
                    _ => {
                        let message = format!("improper relation name (too many dotted names): {}", names.join("."));
                        return Err(PgError::new(SqlState::SYNTAX_ERROR, message));
                    }
                };
                if let Some(found) = self.lookup_class(schema, rel)? {
                    return Ok(Some(found.oid()));
                }
                let pending = self.pending.get().filter(|(ns, pending)| {
                    let named = |s: &str| self.snapshot().namespace(*ns).is_some_and(|n| n.name == s);
                    pending == rel && schema.is_none_or(named)
                });
                Ok(pending.map(|_| crate::pending::PENDING_RELATION))
            }
            RegKind::Type => match parse_type_string(self, name) {
                Ok(t) => Ok(Some(t.oid)),
                Err(e) if e.sqlstate == SqlState::UNDEFINED_OBJECT => Ok(None),
                Err(e) => Err(e),
            },
            RegKind::Proc => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, f) = self.schema_and_name(&names)?;
                let cands = match self.function_candidates(schema, f) {
                    Ok(c) => c,
                    Err(e) if e.sqlstate == SqlState(*b"3F000") => return Ok(None),
                    Err(e) => return Err(e),
                };
                match cands.len() {
                    0 => Ok(None),
                    1 => Ok(Some(cands[0].oid)),
                    _ => Err(PgError::new(
                        SqlState::AMBIGUOUS_FUNCTION,
                        format!("more than one function named \"{}\"", names.join(".")),
                    )),
                }
            }
            RegKind::Procedure => {
                let (names, args) = split_name_and_args(name, false, self.database_text().encoding)?;
                let (schema, f) = self.schema_and_name(&names)?;
                let mut argtypes: Vec<Oid> = Vec::with_capacity(args.len());
                for a in args.iter().flatten() {
                    argtypes.push(parse_type_string(self, a)?.oid);
                }
                let cands = match self.function_candidates(schema, f) {
                    Ok(c) => c,
                    Err(e) if e.sqlstate == SqlState(*b"3F000") => return Ok(None),
                    Err(e) => return Err(e),
                };
                Ok(cands.iter().filter(|c| c.arg_types == argtypes).min_by_key(|c| c.path_pos).map(|c| c.oid))
            }
            RegKind::Oper => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, op) = self.schema_and_name(&names)?;
                // Builtin and user operators along the path (amendment pgarbor-catalog-09).
                let found: Vec<Oid> = match self.operator_candidates(schema, op) {
                    Ok(c) => c.into_iter().map(|c| c.oid).collect(),
                    Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => return Ok(None),
                    Err(e) => return Err(e),
                };
                match found.len() {
                    0 => Ok(None),
                    1 => Ok(Some(found[0])),
                    _ => Err(PgError::new(
                        SqlState::AMBIGUOUS_FUNCTION,
                        format!("more than one operator named {name}"),
                    )),
                }
            }
            RegKind::Operator => {
                let (names, args) = split_name_and_args(name, true, self.database_text().encoding)?;
                let (schema, op) = self.schema_and_name(&names)?;
                // PG parses every argument type before it counts them.
                let mut ids: Vec<Oid> = Vec::with_capacity(args.len());
                for a in &args {
                    ids.push(match a {
                        Some(a) => parse_type_string(self, a)?.oid,
                        None => 0,
                    });
                }
                if args.len() == 1 {
                    return Err(PgError::new(SqlState(*b"42P02"), "missing argument")
                        .with_hint("Use NONE to denote the missing argument of a unary operator."));
                }
                let Ok(ids) = <[Oid; 2]>::try_from(ids) else {
                    return Err(PgError::new(SqlState(*b"54023"), "too many arguments"));
                };
                match self.lookup_operator(schema, op, ids[0], ids[1]) {
                    Ok(o) => Ok(o),
                    Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => Ok(None),
                    Err(e) => Err(e),
                }
            }
            RegKind::Namespace => {
                let names = parse_names(name, self.database_text().encoding)?;
                if names.len() != 1 {
                    return Err(invalid_name_syntax());
                }
                Ok(self.lookup_namespace(&names[0]))
            }
            RegKind::Role => {
                let names = parse_names(name, self.database_text().encoding)?;
                if names.len() != 1 {
                    return Err(invalid_name_syntax());
                }
                Ok(self.snapshot().role_by_name(&names[0]).map(|r| r.oid))
            }
            RegKind::Collation => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, c) = self.schema_and_name(&names)?;
                match self.collation_oid(schema, c) {
                    Ok(o) => Ok(Some(o)),
                    Err(e) if e.sqlstate == SqlState::UNDEFINED_OBJECT || e.sqlstate == SqlState(*b"3F000") => {
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
            RegKind::Config | RegKind::Dictionary => {
                let names = parse_names(name, self.database_text().encoding)?;
                let (schema, object) = self.schema_and_name(&names)?;
                let name = crate::ddl::ext_spec::QName::new(schema.map(str::to_string), object.to_string());
                let found = if matches!(kind, RegKind::Config) {
                    self.lookup_ts_config(&name).map(|c| c.map(|c| c.oid))
                } else {
                    self.lookup_ts_dict(&name).map(|d| d.map(|d| d.oid))
                };
                match found {
                    Err(e) if e.sqlstate == SqlState::INVALID_SCHEMA_NAME => Ok(None),
                    other => other,
                }
            }
        }
    }

    /// reg* output name (module docs).
    // CONTRACT
    pub fn reg_name_impl(&self, kind: RegKind, oid: Oid) -> Result<Option<String>> {
        match kind {
            RegKind::Class => {
                if let Some((ns, name)) = self.pending.get().filter(|_| oid == crate::pending::PENDING_RELATION) {
                    let quoted = pgarbor_types::text::format::quote_identifier(&name)?;
                    return Ok(Some(match self.schema_qualifier(ns, &name, true)? {
                        Some(schema) => {
                            format!("{}.{}", pgarbor_types::text::format::quote_identifier(&schema)?, quoted)
                        }
                        None => quoted,
                    }));
                }
                if self.snapshot().class(oid).is_none() {
                    return Ok(None);
                }
                Ok(Some(self.qualified_class_name(oid)?))
            }
            RegKind::Type => {
                if self.type_info(oid).is_none() {
                    return Ok(None);
                }
                Ok(Some(display_name(self, oid)))
            }
            RegKind::Proc => {
                let Some((name, ns, _)) = self.routine_identity(oid) else {
                    return Ok(None);
                };
                // As regprocout: the bare name only when it alone would be read back as this routine.
                let only = matches!(self.function_candidates(None, &name)?.as_slice(), [c] if c.oid == oid);
                Ok(Some(self.qualified_if_invisible(ns, &name, only)?))
            }
            RegKind::Procedure => {
                let Some((name, ns, args)) = self.routine_identity(oid) else {
                    return Ok(None);
                };
                let vis = self.function_is_visible(oid)?;
                let mut out = self.qualified_if_invisible(ns, &name, vis)?;
                out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&display_name(self, *a));
                }
                out.push(')');
                Ok(Some(out))
            }
            RegKind::Oper => Ok(self.format_oper_name(oid)),
            RegKind::Operator if builtin_operator(oid).is_none() => Ok(self.format_operator(oid)),
            RegKind::Operator => {
                let Some(o) = builtin_operator(oid) else {
                    return Ok(None);
                };
                let mut out = String::from(o.name);
                out.push('(');
                if o.left != 0 {
                    out.push_str(&display_name(self, o.left));
                } else {
                    out.push_str("NONE");
                }
                out.push(',');
                if o.right != 0 {
                    out.push_str(&display_name(self, o.right));
                } else {
                    out.push_str("NONE");
                }
                out.push(')');
                Ok(Some(out))
            }
            RegKind::Namespace => match self.namespace_name_of(oid) {
                Some(n) => Ok(Some(quote_identifier(&n)?)),
                None => Ok(None),
            },
            RegKind::Role => match self.role_name_of(oid) {
                Some(n) => Ok(Some(quote_identifier(&n)?)),
                None => Ok(None),
            },
            RegKind::Collation => Ok(self.format_collation(oid)),
            RegKind::Config => match self.ts_config_by_oid(oid) {
                Some(c) => {
                    let visible = self.ts_config_is_visible(oid)?;
                    Ok(Some(self.qualified_if_invisible(c.namespace, &c.name, visible)?))
                }
                None => Ok(None),
            },
            RegKind::Dictionary => match self.ts_dict_by_oid(oid) {
                Some(d) => {
                    let visible = self.ts_dict_is_visible(oid)?;
                    Ok(Some(self.qualified_if_invisible(d.namespace, &d.name, visible)?))
                }
                None => Ok(None),
            },
        }
    }
}

impl CatalogEnv {
    fn open_collation_uncached(&self, oid: Oid) -> Result<Option<Arc<TextCollation>>> {
        let info = self
            .collation_info(oid)
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for collation {oid}")))?;
        let (locale, rules) = match info.provider {
            b'i' => (info.locale, info.icu_rules),
            b'd' => match self.snapshot().database(self.database()) {
                Some(db) if db.locale_provider == b'i' => (db.locale.clone(), db.icu_rules.clone()),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let locale = locale.ok_or_else(|| PgError::internal("ICU collation without a locale"))?;
        TextCollation::open(&locale, rules.as_deref(), info.deterministic).map(Some)
    }

    pub(crate) fn read_database_text(&self) -> DatabaseText {
        match self.snapshot().database(self.database()) {
            Some(db) => DatabaseText {
                encoding: db.encoding,
                ctype: provider_ctype(db.locale_provider, db.locale.as_deref(), Some(&db.ctype)),
                lc_ctype: provider_ctype(b'c', None, Some(&db.ctype)),
                icu: db.locale_provider == b'i',
            },
            None => DatabaseText::default(),
        }
    }

    /// Whether `collation` orders text by an ICU locale. Every other collation is in code point order.
    pub fn is_icu_collation(&self, collation: Oid) -> bool {
        match collation {
            0 => false,
            pgarbor_types::oids::DEFAULT_COLLATION => self.database_text().icu,
            c => self.collation_info(c).is_some_and(|c| c.provider == b'i'),
        }
    }
}

/// How a collation of `provider` with these names classifies characters.
fn provider_ctype(provider: u8, locale: Option<&str>, ctype: Option<&str>) -> Ctype {
    match (provider, locale, ctype) {
        (b'i', ..) | (b'b', Some("PG_UNICODE_FAST"), _) => Ctype::UnicodeFull,
        (b'b', Some("C"), _) | (b'c', _, Some("C" | "POSIX")) => Ctype::Ascii,
        _ => Ctype::Unicode,
    }
}

impl CatalogEnv {
    /// The explicit cast that `CREATE TYPE .. AS RANGE` makes from the range to its multirange: the multirange
    /// constructor that takes one range.
    fn range_to_multirange(&self, source: Oid, target: Oid) -> Option<StoredCast> {
        let range = self.range_def(source).filter(|r| r.multirange == target)?;
        let TypeDef::Multirange { constructors, .. } = &self.snapshot().type_obj(range.multirange)?.def else { return None };
        let snap = self.snapshot();
        let takes_one = |f: &Oid| snap.function(*f).is_some_and(|f| f.in_arg_types() == [source]);
        let func = constructors.iter().copied().find(takes_one)?;
        Some(StoredCast { source, target, func, context: b'e', method: b'f' })
    }
}

impl TypeEnv for CatalogEnv {
    fn typmod_like(&self, oid: Oid) -> Oid {
        let user = self.snapshot().type_obj(oid);
        match user.map(|t| &t.def) {
            Some(TypeDef::Base(b)) if b.typmod_in != 0 => crate::ddl::base_type::modifiers_of(b.typmod_in).unwrap_or(oid),
            _ => oid,
        }
    }

    fn text_order(&self) -> TextOrder<'_> {
        match self.database_text().encoding {
            // The order of the code points is the order of the bytes.
            UTF8 | LATIN1 | SQL_ASCII => TextOrder::CodePoint,
            encoding => TextOrder::Bytes(encoding),
        }
    }
    fn database_text(&self) -> DatabaseText {
        self.collations.database_text(|| self.read_database_text())
    }
    fn collation_name(&self, oid: Oid) -> Option<String> {
        self.format_collation(oid)
    }
    fn collation_ctype(&self, oid: Oid) -> Ctype {
        let info = self.collation_info(oid);
        info.map_or(Ctype::Unicode, |c| provider_ctype(c.provider, c.locale.as_deref(), c.ctype.as_deref()))
    }
    fn open_collation(&self, oid: Oid) -> Result<Option<Arc<TextCollation>>> {
        self.collations.get(oid, || self.open_collation_uncached(oid))
    }
    fn record_shapes(&self) -> &pgarbor_types::anon_record::RecordShapes {
        &self.record_shapes
    }

    fn type_info(&self, oid: Oid) -> Option<TypeInfo> {
        if let Some(t) = registry::lookup_type(oid) {
            return Some(TypeInfo::from(t));
        }
        self.user_type_info(oid).ok().flatten()
    }
    fn type_order(&self, oid: Oid) -> Option<pgarbor_types::contrib::Order> {
        self.snapshot().type_order(oid)
    }
    fn type_by_name(&self, schema: Option<&str>, typname: &str) -> Option<Oid> {
        self.lookup_type(schema, typname).ok().flatten()
    }
    fn type_by_name_checked(&self, schema: Option<&str>, typname: &str) -> Result<Option<Oid>> {
        self.lookup_type(schema, typname)
    }
    fn enum_labels(&self, oid: Oid) -> Option<Arc<[EnumLabel]>> {
        self.enum_labels_of(oid).ok().flatten()
    }
    fn enum_label_is_uncommitted(&self, enum_oid: Oid, label_oid: Oid) -> bool {
        // A type absent from the committed catalog was created by this transaction: its labels are
        // usable at once (PG only tracks values added to pre-existing types).
        match self.committed().and_then(|c| c.type_obj(enum_oid)).map(|t| &t.def) {
            Some(TypeDef::Enum { labels }) => !labels.iter().any(|l| l.oid == label_oid),
            _ => false,
        }
    }
    fn composite_fields(&self, type_oid: Oid) -> Option<Arc<[CompositeField]>> {
        self.composite_fields_of(type_oid).ok().flatten()
    }
    fn row_version(&self, type_oid: Oid, attnum: usize) -> Option<RowTypeVersion> {
        let Some(UserTypeRef::RowType(relid)) = self.snapshot().user_type(type_oid) else {
            // The relations of the system are not versioned.
            let fields = self.composite_fields(type_oid)?;
            return Some(RowTypeVersion { natts: fields.len(), version: 0 });
        };
        let columns = &self.snapshot().relation(relid)?.columns;
        let version = columns.get(attnum.wrapping_sub(1)).or(columns.last()).map_or(0, |c| c.version);
        Some(RowTypeVersion { natts: columns.len(), version })
    }
    fn rowtype_inherits(&self, child: Oid, parent: Oid) -> bool {
        let snap = self.snapshot();
        // A typed table's row is also a row of its type (PG `typeIsOfTypedTable`).
        if snap.user_relations().into_iter().any(|r| r.rowtype == child && r.of_type == Some(parent)) {
            return true;
        }
        // Upward from the child: the planner asks for each partition of a table, and finding the children of a
        // relation reads them all.
        snap.user_relations().find(|r| r.rowtype == child).is_some_and(|r| snap.inherits_rowtype(r.oid, parent))
    }
    fn range_info(&self, oid: Oid) -> Option<RangeInfo> {
        if let Some(r) = pgarbor_types::range::builtin_range_info(oid) {
            return Some(r);
        }
        let r = self.range_def(oid)?;
        Some(RangeInfo {
            range: oid,
            subtype: r.subtype,
            multirange: r.multirange,
            collation: r.collation,
            subopc: r.opclass,
            canonical: self.internal_symbol(r.canonical).and_then(Canonical::of_symbol),
            subdiff: r.subdiff,
        })
    }
    fn range_of_multirange(&self, oid: Oid) -> Option<Oid> {
        if let Some(r) = pgarbor_types::range::builtin_range_of_multirange(oid) {
            return Some(r);
        }
        match self.snapshot().type_obj(oid).map(|t| &t.def) {
            Some(TypeDef::Multirange { range, .. }) => Some(*range),
            _ => None,
        }
    }
    fn user_cast(&self, source: Oid, target: Oid) -> Option<pgarbor_types::catalog_data::BuiltinCast> {
        use pgarbor_types::catalog_data::{BuiltinCast, CastContext, CastMethod};
        let (oid, c) = match self.stored_casts.find(source, target) {
            Some(c) => (0, c),
            None => match self.snapshot().user_casts().find(|c| c.source == source && c.target == target) {
                Some(c) => (c.oid, StoredCast { source, target, func: c.func, context: c.context, method: c.method }),
                None => (0, self.range_to_multirange(source, target)?),
            },
        };
        Some(BuiltinCast {
            oid,
            source: c.source,
            target: c.target,
            func: c.func,
            context: match c.context {
                b'i' => CastContext::Implicit,
                b'a' => CastContext::Assignment,
                _ => CastContext::Explicit,
            },
            method: match c.method {
                b'f' => CastMethod::Function,
                b'b' => CastMethod::Binary,
                _ => CastMethod::InOut,
            },
        })
    }
    fn ts_config(&self, oid: Oid) -> Option<ConfigDef> {
        self.ts_config_by_oid(oid).map(|c| {
            let headline = self.ts_parser_by_oid(c.parser).is_some_and(|p| p.headline != 0);
            ConfigDef { mappings: c.mappings, headline }
        })
    }
    fn ts_dictionary(&self, oid: Oid) -> Result<Option<std::sync::Arc<pgarbor_types::tslex::Dictionary>>> {
        if self.ts_dict_by_oid(oid).is_none() {
            return Ok(None);
        }
        // The inherent method of the same name initializes the catalog row.
        self.ts_dictionary(oid).map(Some)
    }
    fn user_cast_function(&self, func: Oid) -> Option<(u8, pgarbor_types::catalog_data::Volatility)> {
        let f = self.snapshot().function(func)?;
        let nargs = u8::try_from(f.in_arg_types().len()).ok()?;
        Some((nargs.min(3), f.volatility.to_types()))
    }
    fn reg_lookup(&self, kind: RegKind, name: &str) -> Result<Option<Oid>> {
        self.reg_lookup_impl(kind, name)
    }
    fn reg_as_oid(&self) -> bool {
        self.reg_as_oid
    }
    fn knows_roles(&self) -> bool {
        true
    }
    fn reads_role_oids(&self) -> bool {
        self.reads_role_oids
    }
    fn reg_name(&self, kind: RegKind, oid: Oid) -> Option<String> {
        if let Some(mut seen) = self.reg_seen.as_ref().and_then(|seen| seen.lock().ok()) {
            seen.push((kind, oid));
        }
        self.reg_name_impl(kind, oid).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[test]
    fn builtin_text_search_reg_names() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        assert_eq!(env.reg_lookup_impl(RegKind::Config, "English")?, Some(13248));
        assert_eq!(env.reg_lookup_impl(RegKind::Config, "postgres.pg_catalog.english")?, Some(13248));
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, r#""pg_catalog"."simple""#)?, Some(3765));
        assert_eq!(env.reg_name_impl(RegKind::Config, 13248)?.as_deref(), Some("english"));
        assert_eq!(env.reg_name_impl(RegKind::Dictionary, 13247)?.as_deref(), Some("english_stem"));
        assert_eq!(env.reg_lookup_impl(RegKind::Config, r#""English""#)?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, "public.simple")?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, "english")?, None);
        assert_eq!(env.reg_name_impl(RegKind::Dictionary, 13248)?, None);
        assert_eq!(
            env.reg_lookup_impl(RegKind::Config, "otherdb.pg_catalog.english").unwrap_err().sqlstate,
            SqlState::FEATURE_NOT_SUPPORTED,
        );
        Ok(())
    }

    #[test]
    fn split_names() {
        assert_eq!(split_qualified("public.t", 6).unwrap(), vec!["public", "t"]);
        assert_eq!(split_qualified("\"Mixed\"", 6).unwrap(), vec!["Mixed"]);
        assert_eq!(split_qualified("  A . \"b.c\" ", 6).unwrap(), vec!["a", "b.c"]);
        assert_eq!(split_qualified("\"a\"\"b\"", 6).unwrap(), vec!["a\"b"]);
        assert!(split_qualified("", 6).is_none());
        assert!(split_qualified("a.", 6).is_none());
        assert!(split_qualified(".a", 6).is_none());
        assert!(split_qualified("\"abc", 6).is_none());
        assert!(split_qualified("a b", 6).is_none());
    }

    #[test]
    fn name_and_args() {
        let (n, a) = split_name_and_args("f(integer, numeric(10,2), text[])", false, 6).unwrap();
        assert_eq!(n, vec!["f"]);
        assert_eq!(a.len(), 3);
        assert_eq!(a[1].as_deref(), Some("numeric(10,2)"));
        let (_, a) = split_name_and_args("-(NONE,integer)", true, 6).unwrap();
        assert_eq!(a[0], None);
        assert!(split_name_and_args("f", false, 6).is_err());
        assert!(split_name_and_args("f(integer", false, 6).is_err());
        assert!(split_name_and_args("f(integer,)", false, 6).is_err());
    }

    #[test]
    fn too_many_dotted_names() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let e = env.reg_lookup_impl(RegKind::Class, "a.b.c.d").unwrap_err();
        assert!(e.sqlstate == SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "improper relation name (too many dotted names): a.b.c.d");
        Ok(())
    }

    #[test]
    fn builtin_composite_fields() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let f = env.composite_fields_of(83)?.expect("pg_class rowtype");
        assert_eq!(f.len(), 34);
        assert_eq!(f[0].name, "oid");
        assert!(env.composite_fields_of(23)?.is_none());
        Ok(())
    }

    #[test]
    fn documented_reg_names_round_trip_through_type_env() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        for (kind, name, oid) in [
            (RegKind::Namespace, "pg_catalog", 11),
            (RegKind::Config, "english", 13248),
            (RegKind::Dictionary, "simple", 3765),
            (RegKind::Collation, r#""POSIX""#, 951),
            (RegKind::Role, "pg_monitor", 3373),
        ] {
            assert_eq!(env.reg_lookup(kind, name)?, Some(oid), "{name}");
            assert_eq!(env.reg_name(kind, oid).as_deref(), Some(name), "{name}");
        }
        assert_eq!(env.reg_lookup(RegKind::Collation, "POSIX")?, None);
        assert_eq!(env.reg_lookup(RegKind::Namespace, "pg_no_such_schema")?, None);
        Ok(())
    }

    #[test]
    fn reg_text_search_keeps_configuration_and_dictionary_oids_separate() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let config = env.reg_lookup_impl(RegKind::Config, "simple")?.expect("simple configuration");
        let dict = env.reg_lookup_impl(RegKind::Dictionary, "simple")?.expect("simple dictionary");
        assert_ne!(config, dict);
        for (kind, oid, other) in
            [(RegKind::Config, config, dict), (RegKind::Dictionary, dict, config)]
        {
            assert_eq!(env.reg_lookup_impl(kind, "PG_CATALOG.SIMPLE")?, Some(oid));
            assert_eq!(env.reg_lookup_impl(kind, r#"pg_catalog."Simple""#)?, None);
            assert_eq!(env.reg_lookup_impl(kind, "public.simple")?, None);
            assert_eq!(env.reg_name_impl(kind, oid)?.as_deref(), Some("simple"));
            assert_eq!(env.reg_name_impl(kind, other)?, None);
        }
        for (kind, name) in [(RegKind::Config, "english"), (RegKind::Dictionary, "english_stem")] {
            let oid = env.reg_lookup_impl(kind, name)?.expect("built-in text search object");
            assert_eq!(env.reg_name_impl(kind, oid)?.as_deref(), Some(name));
        }
        assert_eq!(env.reg_lookup_impl(RegKind::Dictionary, "english")?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Config, "english_stem")?, None);
        Ok(())
    }

    #[test]
    fn reg_namespace_role_and_oper() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let pg_catalog = env.reg_lookup_impl(RegKind::Namespace, "pg_catalog")?.expect("pg_catalog");
        assert_eq!(env.reg_name_impl(RegKind::Namespace, pg_catalog)?.as_deref(), Some("pg_catalog"));
        assert_eq!(env.reg_lookup_impl(RegKind::Namespace, "nosuch")?, None);
        assert_eq!(env.reg_lookup_impl(RegKind::Role, "nosuchrole")?, None);
        let op = env.reg_lookup_impl(RegKind::Operator, "+(integer,integer)")?.expect("int4pl op");
        assert_eq!(env.reg_name_impl(RegKind::Operator, op)?.as_deref(), Some("+(integer,integer)"));
        // regoperout: bare only when the name has exactly one candidate (`+` has many).
        assert_eq!(env.reg_name_impl(RegKind::Oper, op)?.as_deref(), Some("pg_catalog.+"));
        Ok(())
    }

    #[test]
    fn reg_class_roundtrip_builtin() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let oid = env.reg_lookup_impl(RegKind::Class, "pg_class")?.expect("pg_class");
        assert_eq!(oid, 1259);
        assert_eq!(env.reg_name_impl(RegKind::Class, oid)?.as_deref(), Some("pg_class"));
        assert_eq!(env.reg_lookup_impl(RegKind::Class, "no_such_rel")?, None);
        assert_eq!(env.reg_name_impl(RegKind::Class, 4_000_000)?, None);
        Ok(())
    }
}
