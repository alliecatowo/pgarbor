//! `CREATE TYPE name (INPUT = f, OUTPUT = g, ...)` and `ALTER TYPE name SET (...)`. PG source:
//! `commands/typecmds.c` (`DefineType`, `AlterType`, `findType*Function`), `catalog/pg_type.c`
//! (`TypeCreate` layout checks).
//!
//! PGArbor loads no machine code, so the I/O functions of a base type are `LANGUAGE internal`
//! functions over a builtin type's I/O code. The type's values are then that builtin type's values
//! (`pgarbor_types::io`), and the declared layout must be that type's layout: PostgreSQL would
//! misread memory where they differ, PGArbor refuses the definition.
use super::ext_operator::{def_bool, def_qname, def_string, def_typename, func_rettype, func_signature, lookup_func_exact, resolve_tn};
use super::ext_spec::{DefItem, DefVal, QName};
use super::range_type::conflicting_options;
use super::typedef::non_canonical_array_name;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use crate::vrel::pg_type::builtin_typmod;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{names::display_name, oids};

const LEASE: &str = "CAT-18";

/// Options of CREATE TYPE, in PostgreSQL's spelling.
const OPTIONS: &[&str] = &[
    "like", "internallength", "input", "output", "receive", "send", "typmod_in", "typmod_out", "analyze", "subscript",
    "category", "preferred", "delimiter", "element", "default", "passedbyvalue", "alignment", "storage", "collatable",
];

/// The options ALTER TYPE may set; the others are fixed when the type is created.
const ALTERABLE: &[&str] = &["storage", "receive", "send", "typmod_in", "typmod_out", "analyze", "subscript"];

fn canonical_option(name: &str) -> &str {
    if name == "analyse" { "analyze" } else { name }
}

fn invalid_definition(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_OBJECT_DEFINITION, msg)
}

fn invalid_value(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

/// PG `defGetTypeLength`.
fn type_length(d: &DefItem) -> Result<i16> {
    let bad = |shown: &str| PgError::new(SqlState::SYNTAX_ERROR, format!("invalid argument for {}: \"{shown}\"", d.name));
    let text = def_string(d)?;
    match &d.value {
        Some(DefVal::Number(n)) => n.parse::<i16>().map_err(|_| bad(n)),
        _ if text.eq_ignore_ascii_case("variable") => Ok(-1),
        _ => Err(bad(&text)),
    }
}

fn alignment(d: &DefItem) -> Result<u8> {
    let text = def_string(d)?;
    let name = text.to_ascii_lowercase();
    Ok(match name.strip_prefix("pg_catalog.").unwrap_or(&name) {
        "double" | "float8" | "double precision" => b'd',
        "int4" | "int" | "integer" => b'i',
        "int2" | "smallint" => b's',
        "char" | "character" | "bpchar" => b'c',
        _ => return Err(invalid_value(format!("alignment \"{text}\" not recognized"))),
    })
}

fn storage(d: &DefItem) -> Result<u8> {
    let text = def_string(d)?;
    Ok(match text.to_ascii_lowercase().as_str() {
        "plain" => b'p',
        "external" => b'e',
        "extended" => b'x',
        "main" => b'm',
        _ => return Err(invalid_value(format!("storage \"{text}\" not recognized"))),
    })
}

fn category(d: &DefItem) -> Result<u8> {
    let text = def_string(d)?;
    match text.bytes().next() {
        Some(c @ 32..=126) => Ok(c),
        _ => Err(invalid_value(format!("invalid type category \"{text}\": must be simple ASCII"))),
    }
}

/// The layout rules of PG `TypeCreate`.
fn check_layout(len: i16, byval: bool, align: u8, storage: u8) -> Result<()> {
    let shown = align as char;
    if len <= 0 && !matches!(len, -1 | -2) {
        return Err(invalid_definition(format!("invalid type internal size {len}")));
    }
    if byval {
        let wanted = match len {
            1 => b'c',
            2 => b's',
            4 => b'i',
            8 => b'd',
            _ => return Err(invalid_definition(format!("internal size {len} is invalid for passed-by-value type"))),
        };
        if align != wanted {
            return Err(invalid_definition(format!(
                "alignment \"{shown}\" is invalid for passed-by-value type of size {len}"
            )));
        }
    } else if (len == -1 && !matches!(align, b'i' | b'd')) || (len == -2 && align != b'c') {
        return Err(invalid_definition(format!("alignment \"{shown}\" is invalid for variable-length type")));
    }
    if storage != b'p' && len != -1 {
        return Err(fixed_size_storage());
    }
    Ok(())
}

fn fixed_size_storage() -> PgError {
    invalid_definition("fixed-size types must have storage PLAIN")
}

/// The builtin types whose modifier functions a user type can be declared with.
const WITH_MODIFIERS: [Oid; 5] = [oids::NUMERIC, oids::VARCHAR, oids::BPCHAR, oids::BIT, oids::VARBIT];

/// The builtin type whose `typmod_in` is `function`.
pub(crate) fn modifiers_of(function: Oid) -> Option<Oid> {
    WITH_MODIFIERS.into_iter().find(|&ty| builtin_typmod(ty).0 == function)
}

/// A support function of a type that is not one of its I/O functions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Support {
    TypmodIn,
    TypmodOut,
    Analyze,
    Subscript,
}

impl Support {
    fn option(self) -> &'static str {
        match self {
            Support::TypmodIn => "typmod_in",
            Support::TypmodOut => "typmod_out",
            Support::Analyze => "analyze",
            Support::Subscript => "subscript",
        }
    }
}

/// An I/O support function of a type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Input,
    Output,
    Receive,
    Send,
}

impl Role {
    fn word(self) -> &'static str {
        match self {
            Role::Input => "input",
            Role::Output => "output",
            Role::Receive => "receive",
            Role::Send => "send",
        }
    }
}

/// A looked-up I/O function and its C symbol.
#[derive(Clone, Default)]
struct IoFunction {
    oid: Oid,
    symbol: String,
}

impl<'a> CatalogTxn<'a> {
    /// PG `findTypeInputFunction` and its siblings.
    fn type_io_function(&mut self, env: &CatalogEnv, role: Role, name: &QName, ty: Oid) -> Result<IoFunction> {
        let (first, ret) = match role {
            Role::Input => (oids::CSTRING, ty),
            Role::Receive => (oids::INTERNAL, ty),
            Role::Output => (ty, oids::CSTRING),
            Role::Send => (ty, oids::BYTEA),
        };
        let mut found = lookup_func_exact(env, name, &[first], true)?;
        if matches!(role, Role::Input | Role::Receive) {
            // The form that also takes the type parameter and modifier.
            let long = lookup_func_exact(env, name, &[first, oids::OID, oids::INT4], true)?;
            if found.is_some() && long.is_some() {
                return Err(PgError::new(
                    SqlState::AMBIGUOUS_FUNCTION,
                    format!("type {} function {} has multiple matches", role.word(), name.display()),
                ));
            }
            found = found.or(long);
        }
        let Some(f) = found else {
            return Err(errors::function_does_not_exist(&func_signature(env, name, &[first])));
        };
        if func_rettype(env, f) != ret {
            return Err(invalid_definition(format!(
                "type {} function {} must return type {}",
                role.word(),
                name.display(),
                display_name(env, ret)
            )));
        }
        if env.snapshot().function(f).is_some_and(|f| f.volatility == FuncVolatility::Volatile) {
            self.notice(
                invalid_definition(format!("type {} function {} should not be volatile", role.word(), name.display()))
                    .with_severity(Severity::Warning),
            );
        }
        // A function of a native library will do where its type's values are known.
        let native = env.snapshot().function(f).filter(|f| f.probin.is_some()).and_then(|f| {
            pgarbor_types::native_io::symbol_name(&f.body)
        });
        let symbol = env.internal_symbol(f).or(native).ok_or_else(|| {
            PgError::unimplemented(LEASE, format!("base type whose {} function is not LANGUAGE internal", role.word()))
        })?;
        Ok(IoFunction { oid: f, symbol: symbol.to_string() })
    }

    /// PG `findTypeTypmodinFunction` and its siblings. Only functions whose work PGArbor does itself are
    /// accepted: a builtin type's modifiers, any analyze function (it only gathers statistics) and the raw
    /// array subscripting.
    fn type_support_function(&mut self, env: &CatalogEnv, kind: Support, name: &QName) -> Result<Oid> {
        let (argument, returns, what, volatile) = match kind {
            Support::TypmodIn => (oids::CSTRING_ARRAY, oids::INT4, "typmod_in function", Some("type modifier input function")),
            Support::TypmodOut => (oids::INT4, oids::CSTRING, "typmod_out function", Some("type modifier output function")),
            Support::Analyze => (oids::INTERNAL, oids::BOOL, "type analyze function", None),
            Support::Subscript => (oids::INTERNAL, oids::INTERNAL, "type subscripting function", None),
        };
        let Some(f) = lookup_func_exact(env, name, &[argument], true)? else {
            return Err(errors::function_does_not_exist(&func_signature(env, name, &[argument])));
        };
        if func_rettype(env, f) != returns {
            return Err(invalid_definition(format!(
                "{what} {} must return type {}",
                name.display(),
                display_name(env, returns)
            )));
        }
        let symbol = env.internal_symbol(f);
        if kind == Support::Subscript {
            if symbol == Some("array_subscript_handler") {
                return Err(invalid_definition(format!(
                    "user-defined types cannot use subscripting function {}",
                    name.display()
                )));
            }
            if symbol != Some("raw_array_subscript_handler") {
                return Err(PgError::unimplemented(LEASE, "this type subscripting function"));
            }
        }
        if let Some(what) = volatile {
            if env.snapshot().function(f).is_some_and(|f| f.volatility == FuncVolatility::Volatile) {
                self.notice(
                    invalid_definition(format!("{what} {} should not be volatile", name.display()))
                        .with_severity(Severity::Warning),
                );
            }
        }
        // A modifier function has to be PostgreSQL's own: its type says what the modifier means.
        let builtin = f < pgarbor_common::FIRST_NORMAL_OID;
        let known = match kind {
            Support::TypmodIn => builtin && modifiers_of(f).is_some(),
            Support::TypmodOut => builtin && WITH_MODIFIERS.iter().any(|&ty| builtin_typmod(ty).1 == f),
            Support::Analyze => symbol.is_some(),
            Support::Subscript => true,
        };
        if !known {
            return Err(PgError::unimplemented(LEASE, format!("CREATE TYPE option {}", kind.option())));
        }
        Ok(f)
    }

    /// `CREATE TYPE name (...)`. Returns the type OID.
    pub fn create_base_type(&mut self, name: &QName, defs: &[DefItem]) -> Result<Oid> {
        self.require_superuser_for_base_type()?;
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        self.require_schema_create(ns)?;
        let Some(shell) = self.shell_to_define(ns, &name.name)? else {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("type \"{}\" does not exist", name.name)).with_hint(
                "Create the type as a shell type, then create its I/O functions, then do a full CREATE TYPE.",
            ));
        };
        let env = self.env()?;

        let mut given: Vec<(&str, &DefItem)> = Vec::new();
        for d in defs {
            let option = canonical_option(&d.name);
            if !OPTIONS.contains(&option) {
                // PostgreSQL has always ignored unknown options here, with a warning.
                let mut w = PgError::new(SqlState::SYNTAX_ERROR, format!("type attribute \"{}\" not recognized", d.name))
                    .with_severity(Severity::Warning);
                w.position = d.pos;
                self.notice(w);
                continue;
            }
            if given.iter().any(|(o, _)| *o == option) {
                return Err(conflicting_options(d));
            }
            given.push((option, d));
        }
        let option = |name: &str| given.iter().find(|(o, _)| *o == name).map(|(_, d)| *d);

        let (mut len, mut byval, mut align, mut store) = (-1i16, false, b'i', b'p');
        if let Some(d) = option("like") {
            // PG points an unknown LIKE type at the type name in the statement.
            let like = resolve_tn(&env, &def_typename(d)?.0).map_err(|mut e| {
                e.position = d.arg_pos;
                e
            })?;
            let info = env.type_info(like).ok_or_else(|| errors::cache_lookup_failed("type", like))?;
            (len, byval, align, store) = (info.len, info.byval, info.align, info.storage);
        }
        if let Some(d) = option("internallength") {
            len = type_length(d)?;
        }
        let function_name = |name: &str| option(name).map(def_qname).transpose();
        let input_name = function_name("input")?;
        let output_name = function_name("output")?;
        let receive_name = function_name("receive")?;
        let send_name = function_name("send")?;
        let typmod_in = function_name("typmod_in")?;
        let typmod_out = function_name("typmod_out")?;
        let mut base = BaseTypeDef {
            input: 0,
            output: 0,
            receive: 0,
            send: 0,
            input_symbol: String::new(),
            output_symbol: String::new(),
            receive_symbol: String::new(),
            send_symbol: String::new(),
            typmod_in: 0,
            typmod_out: 0,
            analyze: 0,
            subscript: 0,
            len,
            byval,
            category: option("category").map(category).transpose()?.unwrap_or(b'U'),
            preferred: option("preferred").map(def_bool).transpose()?.unwrap_or(false),
            delim: b',',
            elem: 0,
            align,
            storage: store,
            collation: 0,
            default: None,
        };
        if let Some(d) = option("delimiter") {
            base.delim = def_string(d)?.bytes().next().unwrap_or(0);
        }
        if let Some(d) = option("element") {
            base.elem = resolve_tn(&env, &def_typename(d)?.0)?;
            if env.type_info(base.elem).is_some_and(|t| t.is_pseudo()) {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("array element type cannot be {}", display_name(&env, base.elem)),
                ));
            }
        }
        base.default = option("default").map(def_string).transpose()?;
        if let Some(d) = option("passedbyvalue") {
            base.byval = def_bool(d)?;
        }
        if let Some(d) = option("alignment") {
            base.align = alignment(d)?;
        }
        if let Some(d) = option("storage") {
            base.storage = storage(d)?;
        }
        if option("collatable").map(def_bool).transpose()?.unwrap_or(false) {
            base.collation = oids::DEFAULT_COLLATION;
        }

        let input_name = input_name.ok_or_else(|| invalid_definition("type input function must be specified"))?;
        let output_name = output_name.ok_or_else(|| invalid_definition("type output function must be specified"))?;
        if typmod_in.is_none() && typmod_out.is_some() {
            return Err(invalid_definition(
                "type modifier output function is useless without a type modifier input function",
            ));
        }
        let input = self.type_io_function(&env, Role::Input, &input_name, shell.oid)?;
        let output = self.type_io_function(&env, Role::Output, &output_name, shell.oid)?;
        let receive = match &receive_name {
            Some(n) => self.type_io_function(&env, Role::Receive, n, shell.oid)?,
            None => IoFunction::default(),
        };
        let send = match &send_name {
            Some(n) => self.type_io_function(&env, Role::Send, n, shell.oid)?,
            None => IoFunction::default(),
        };
        let analyze = function_name("analyze")?;
        let subscript = function_name("subscript")?;
        for (kind, name, slot) in [
            (Support::TypmodIn, &typmod_in, &mut base.typmod_in),
            (Support::TypmodOut, &typmod_out, &mut base.typmod_out),
            (Support::Subscript, &subscript, &mut base.subscript),
            (Support::Analyze, &analyze, &mut base.analyze),
        ] {
            if let Some(name) = name {
                *slot = self.type_support_function(&env, kind, name)?;
            }
        }
        if base.elem != 0 && base.subscript == 0 {
            // A fixed-size type made of fixed-size elements is subscripted as raw memory.
            let fixed = env.type_info(base.elem).is_some_and(|t| t.len > 0);
            if !(base.len > 0 && !base.byval && fixed) {
                return Err(invalid_definition("element type cannot be specified without a subscripting function"));
            }
            base.subscript = crate::vrel::pg_type::regproc_oid("raw_array_subscript_handler");
        }
        check_layout(base.len, base.byval, base.align, base.storage)?;
        (base.input, base.input_symbol) = (input.oid, input.symbol);
        (base.output, base.output_symbol) = (output.oid, output.symbol);
        (base.receive, base.receive_symbol) = (receive.oid, receive.symbol);
        (base.send, base.send_symbol) = (send.oid, send.symbol);
        check_physical_type(&base)?;

        self.require_owner(&ObjectAddress::type_(shell.oid))?;
        let array_type = self.new_oid()?;
        let snap = self.snapshot()?;
        let array_name = naming::choose_array_type_name(&snap, ns, &name.name, &[])?;
        self.put(CatalogObject::Type(TypeObj {
            array_type,
            array_type_name: non_canonical_array_name(&name.name, array_name),
            def: TypeDef::Base(Box::new(base)),
            ..shell.clone()
        }))?;
        Ok(shell.oid)
    }

    /// `ALTER TYPE name SET (...)` (PG `AlterType`).
    pub fn alter_base_type(&mut self, ty: Oid, defs: &[DefItem]) -> Result<()> {
        let env = self.env()?;
        let info = env.type_info(ty).ok_or_else(|| errors::cache_lookup_failed("type", ty))?;
        let mut new_storage = None;
        let mut functions: Vec<(Role, Option<QName>)> = Vec::new();
        let mut support: Vec<(Support, Option<QName>)> = Vec::new();
        let mut needs_superuser = false;
        for d in defs {
            let option = canonical_option(&d.name);
            if !ALTERABLE.contains(&option) {
                let what = if OPTIONS.contains(&option) { "cannot be changed" } else { "not recognized" };
                return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("type attribute \"{}\" {what}", d.name)));
            }
            if option == "storage" {
                let s = storage(d)?;
                if s != b'p' && info.len != -1 {
                    return Err(fixed_size_storage());
                }
                if s == b'p' && info.storage != b'p' {
                    return Err(invalid_definition("cannot change type's storage to PLAIN"));
                }
                needs_superuser |= s != b'p' && info.storage == b'p';
                new_storage = Some(s);
                continue;
            }
            needs_superuser = true;
            let name = d.value.as_ref().map(|_| def_qname(d)).transpose()?;
            match option {
                "receive" => functions.push((Role::Receive, name)),
                "send" => functions.push((Role::Send, name)),
                "typmod_in" => support.push((Support::TypmodIn, name)),
                "typmod_out" => support.push((Support::TypmodOut, name)),
                "analyze" => support.push((Support::Analyze, name)),
                _ => support.push((Support::Subscript, name)),
            }
        }
        if needs_superuser {
            let cur = self.current_user();
            if !self.is_superuser(cur)? {
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser to alter a type"));
            }
        } else {
            self.require_owner(&ObjectAddress::type_(ty))?;
        }
        if info.typtype != b'b' || info.is_array() {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{} is not a base type", display_name(&env, ty))));
        }
        if !self.data.types.contains_key(&ty) {
            // A builtin type: its row is compiled in.
            if functions.is_empty() && support.is_empty() && new_storage.is_none_or(|s| s == info.storage) {
                return Ok(());
            }
            return Err(PgError::unimplemented(LEASE, "ALTER TYPE SET on a builtin type"));
        }
        let mut found = Vec::new();
        for (role, name) in &functions {
            let f = match name {
                Some(n) => self.type_io_function(&env, *role, n, ty)?,
                None => IoFunction::default(),
            };
            found.push((*role, f));
        }
        let mut supporting = Vec::new();
        for (kind, name) in &support {
            let f = match name {
                Some(n) => self.type_support_function(&env, *kind, n)?,
                None => 0,
            };
            supporting.push((*kind, f));
        }
        self.update_type(ty, |t| {
            let TypeDef::Base(base) = &mut t.def else {
                return Err(PgError::internal("ALTER TYPE SET target is not a base type"));
            };
            if let Some(s) = new_storage {
                base.storage = s;
            }
            for (role, f) in found {
                match role {
                    Role::Receive => (base.receive, base.receive_symbol) = (f.oid, f.symbol),
                    Role::Send => (base.send, base.send_symbol) = (f.oid, f.symbol),
                    Role::Input | Role::Output => {}
                }
            }
            for (kind, f) in supporting {
                match kind {
                    Support::TypmodIn => base.typmod_in = f,
                    Support::TypmodOut => base.typmod_out = f,
                    Support::Analyze => base.analyze = f,
                    Support::Subscript => base.subscript = f,
                }
            }
            check_physical_type(base)
        })
    }
}

/// The I/O functions must all belong to one builtin type, whose layout the definition declares.
fn check_physical_type(base: &BaseTypeDef) -> Result<()> {
    if let Some(native) = pgarbor_types::native_io::by_input(&base.input_symbol) {
        let alone = base.receive_symbol.is_empty() && base.send_symbol.is_empty();
        if base.output_symbol != native.output || !alone || base.len != native.len || base.byval {
            return Err(PgError::unimplemented(LEASE, "this definition of a native library's type"));
        }
        return Ok(());
    }
    let Some(physical) = pgarbor_types::io::builtin_with_input(&base.input_symbol) else {
        return Err(PgError::unimplemented(LEASE, format!("base type with input function \"{}\"", base.input_symbol)));
    };
    // A builtin input function reads the modifier of its own type only.
    if base.typmod_in != 0 && modifiers_of(base.typmod_in) != Some(physical.oid) {
        return Err(PgError::unimplemented(LEASE, "CREATE TYPE option typmod_in"));
    }
    let same = |symbol: &str, of_type: &str| symbol.is_empty() || symbol == of_type;
    if !same(&base.output_symbol, physical.output)
        || !same(&base.receive_symbol, physical.receive)
        || !same(&base.send_symbol, physical.send)
    {
        return Err(PgError::unimplemented(LEASE, "base type whose I/O functions belong to different builtin types"));
    }
    // A definition whose layout differs is allowed, as PostgreSQL allows it; its values are refused
    // (`pgarbor_types::io`), where PostgreSQL would misread memory.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(r: Result<()>) -> String {
        r.err().map(|e| e.into_inner().message).unwrap_or_default()
    }

    #[test]
    fn layout_rules() {
        assert!(check_layout(4, true, b'i', b'p').is_ok());
        assert!(check_layout(-1, false, b'i', b'x').is_ok());
        assert_eq!(message(check_layout(0, false, b'i', b'p')), "invalid type internal size 0");
        assert_eq!(message(check_layout(3, true, b'i', b'p')), "internal size 3 is invalid for passed-by-value type");
        assert_eq!(
            message(check_layout(4, true, b'd', b'p')),
            "alignment \"d\" is invalid for passed-by-value type of size 4"
        );
        assert_eq!(message(check_layout(-1, false, b'c', b'p')), "alignment \"c\" is invalid for variable-length type");
        assert_eq!(message(check_layout(8, false, b'd', b'm')), "fixed-size types must have storage PLAIN");
    }
}
