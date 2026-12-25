//! `CREATE TYPE name AS RANGE (...)` and `CREATE TYPE name` (shell types). PG sources:
//! `commands/typecmds.c` (`DefineRange`, `makeRangeConstructors`, `makeMultirangeConstructors`),
//! `catalog/pg_type.c` (`TypeShellMake`, `makeMultirangeTypeName`).
//!
//! A range type is five kinds of object made at once: the range [`TypeObj`], its array type, the
//! multirange [`TypeObj`] with its array type, and the constructor functions
//! `name(sub, sub)`, `name(sub, sub, text)`, `multi()`, `multi(range)` and `multi(VARIADIC range[])`.
//! The constructors are ordinary `LANGUAGE internal` functions whose symbols
//! (`range_constructor2`, ...) `pgarbor_types::range` implements for every range type. The multirange
//! and the constructors depend INTERNALly on the type they serve (`depend.rs`).
use super::ext_operator::{def_qname, def_typename, func_rettype, func_signature, lookup_func_exact, resolve_tn};
use super::ext_spec::{DefItem, QName};
use crate::index_am::{default_opclass, support_proc, type_opclass};
use crate::builtin::{BOOTSTRAP_SUPERUSER, LANG_INTERNAL};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::{names::display_name, oids};

/// `pg_am.oid` of btree.
const BTREE_AM: Oid = 403;
/// Lease of the range features that are refused rather than guessed.
const LEASE: &str = "CAT-18";

/// 42601 `conflicting or redundant options` at the repeated option.
pub(super) fn conflicting_options(d: &DefItem) -> PgError {
    let mut e = PgError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options");
    e.position = d.pos;
    e
}

/// The written options of `AS RANGE (...)`.
#[derive(Default)]
struct RangeOptions<'d> {
    subtype: Option<&'d DefItem>,
    subtype_opclass: Option<&'d DefItem>,
    collation: Option<&'d DefItem>,
    canonical: Option<&'d DefItem>,
    subtype_diff: Option<&'d DefItem>,
    multirange_type_name: Option<&'d DefItem>,
}

impl<'d> RangeOptions<'d> {
    fn slot(&mut self, name: &str) -> Option<&mut Option<&'d DefItem>> {
        Some(match name {
            "subtype" => &mut self.subtype,
            "subtype_opclass" => &mut self.subtype_opclass,
            "collation" => &mut self.collation,
            "canonical" => &mut self.canonical,
            "subtype_diff" => &mut self.subtype_diff,
            "multirange_type_name" => &mut self.multirange_type_name,
            _ => return None,
        })
    }
}

/// `makeMultirangeTypeName`: the first `range` in the name becomes `multirange`, else `_multirange`
/// is appended; the result fits a `name`.
fn multirange_type_name(range: &str) -> String {
    let name = match range.find("range") {
        Some(at) => format!("{}multi{}", &range[..at], &range[at..]),
        None => format!("{}_multirange", naming::clip(range, 52)),
    };
    naming::clip(&name, naming::MAX_IDENTIFIER_BYTES).to_string()
}

/// A `LANGUAGE internal` constructor `name(args) RETURNS ret`.
fn constructor(name: &str, ns: Oid, ret: Oid, symbol: &str, args: Vec<(ArgMode, Oid)>, strict: bool) -> Function {
    Function {
        probin: None,
        oid: 0,
        name: name.to_string(),
        namespace: ns,
        owner: 0,
        kind: FuncKind::Function,
        language: LANG_INTERNAL,
        args: args
            .into_iter()
            .map(|(mode, type_oid)| FuncArg { name: String::new(), type_oid, mode, default: None })
            .collect(),
        ret,
        retset: false,
        volatility: FuncVolatility::Immutable,
        strict,
        security_definer: false,
        leakproof: false,
        parallel: b's',
        cost: 1.0,
        rows: 0.0,
        body: symbol.to_string(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
    }
}

/// PG `findRangeSubOpclass`: the named btree operator class if it takes the subtype, or the default.
fn range_opclass(env: &CatalogEnv, written: Option<&DefItem>, subtype: Oid) -> Result<Oid> {
    let Some(d) = written else {
        return default_opclass(env, subtype, IndexMethod::Btree).ok_or_else(|| {
            let mut e = errors::no_default_opclass(&display_name(env, subtype), "btree");
            e.hint = Some(
                "You must specify an operator class for the range type or define a default operator class for the subtype."
                    .to_string(),
            );
            e
        });
    };
    let name = def_qname(d)?;
    let opclass = env.lookup_opclass(BTREE_AM, name.schema.as_deref(), &name.name)?.ok_or_else(|| {
        PgError::new(
            SqlState::UNDEFINED_OBJECT,
            format!("operator class \"{}\" does not exist for access method \"btree\"", name.display()),
        )
    })?;
    let input = env.opclass_info(opclass).map(|c| c.input_type).unwrap_or(0);
    if !pgarbor_types::cast::lookup::is_binary_coercible(env, subtype, input)? {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!("operator class \"{}\" does not accept data type {}", name.display(), display_name(env, subtype)),
        ));
    }
    Ok(opclass)
}

/// Refuse the operator classes whose order is not the subtype's own: range values are compared with
/// the subtype's default btree order. Text compares by code point under every collation, so the
/// `*_pattern_ops` classes agree with it.
fn check_opclass_order(env: &CatalogEnv, opclass: Oid, subtype: Oid) -> Result<()> {
    let compare = |class: Oid| support_proc(env, class, 1);
    let own = type_opclass(env, subtype, BTREE_AM);
    if own.is_some_and(|own| own == opclass || compare(own).is_some() && compare(own) == compare(opclass)) {
        return Ok(());
    }
    let info = env.opclass_info(opclass);
    let same_order = opclass < FIRST_NORMAL_OID
        && info.as_ref().is_some_and(|c| {
            c.name.ends_with("_pattern_ops") || default_opclass(env, c.input_type, IndexMethod::Btree) == Some(opclass)
        });
    if same_order {
        return Ok(());
    }
    let name = info.map(|c| c.name).unwrap_or_else(|| opclass.to_string());
    Err(PgError::unimplemented(LEASE, format!("range type ordered by operator class \"{name}\"")))
}

/// PG `findRangeSubtypeDiffFunction`.
fn subtype_diff_function(env: &CatalogEnv, name: &QName, subtype: Oid) -> Result<Oid> {
    let args = [subtype, subtype];
    let f = lookup_func_exact(env, name, &args, false)?.unwrap_or(0);
    if func_rettype(env, f) != oids::FLOAT8 {
        return Err(PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!(
                "range subtype diff function {} must return type double precision",
                func_signature(env, name, &args)
            ),
        ));
    }
    check_immutable(env, f, "range subtype diff function", &func_signature(env, name, &args))?;
    Ok(f)
}

fn check_immutable(env: &CatalogEnv, f: Oid, what: &str, signature: &str) -> Result<()> {
    let immutable = match pgarbor_types::catalog_data::builtin_proc(f) {
        Some(p) => p.volatility == pgarbor_types::catalog_data::Volatility::Immutable,
        None => env.snapshot().function(f).is_some_and(|f| f.volatility == FuncVolatility::Immutable),
    };
    if immutable {
        return Ok(());
    }
    Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("{what} {signature} must be immutable")))
}

impl<'a> CatalogTxn<'a> {
    /// The type a CREATE TYPE of `ns.name` fills in: a shell of that name, or `None` when the name is
    /// free (an automatic array type in the way is renamed). A defined type is 42710.
    pub(super) fn shell_to_define(&mut self, ns: Oid, name: &str) -> Result<Option<TypeObj>> {
        let snap = self.snapshot()?;
        let shell = snap.user_type_in_namespace(ns, name).and_then(|oid| snap.type_obj(oid)).filter(|t| t.is_shell()).cloned();
        if shell.is_none() {
            self.check_type_name_free(ns, name)?;
        }
        Ok(shell)
    }

    /// `CREATE TYPE name;` (PG `TypeShellMake`). Returns the type OID.
    pub fn create_shell_type(&mut self, name: &QName) -> Result<Oid> {
        self.require_superuser_for_base_type()?;
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        self.require_schema_create(ns)?;
        self.ensure_temp_namespace(ns)?;
        self.check_type_name_free(ns, &name.name)?;
        self.put_shell_type(ns, &name.name)
    }

    /// The shell that CREATE FUNCTION makes for an undefined return type (PG `compute_return_type`): it needs
    /// CREATE on the schema and no superuser, unlike `CREATE TYPE name;`.
    pub fn create_return_shell(&mut self, name: &QName) -> Result<Oid> {
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        self.require_schema_create(ns)?;
        self.ensure_temp_namespace(ns)?;
        self.check_type_name_free(ns, &name.name)?;
        self.put_shell_type(ns, &name.name)
    }

    pub(super) fn require_superuser_for_base_type(&mut self) -> Result<()> {
        let cur = self.current_user();
        if self.is_superuser(cur)? {
            return Ok(());
        }
        Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser to create a base type"))
    }

    pub(super) fn put_shell_type(&mut self, ns: Oid, name: &str) -> Result<Oid> {
        let oid = self.new_oid()?;
        self.put(CatalogObject::Type(TypeObj {
            oid,
            name: name.to_string(),
            namespace: ns,
            owner: self.current_user(),
            array_type: 0,
            array_type_name: None,
            def: TypeDef::Shell,
            acl: None,
        }))?;
        self.record_created(ObjectAddress::type_(oid));
        Ok(oid)
    }

    /// `CREATE TYPE name AS RANGE (...)` (PG `DefineRange`). Returns the range type's OID.
    pub fn create_range_type(&mut self, name: &QName, defs: &[DefItem]) -> Result<Oid> {
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        self.require_schema_create(ns)?;
        self.ensure_temp_namespace(ns)?;
        let shell = self.shell_to_define(ns, &name.name)?;
        let env = self.env()?;

        let mut opts = RangeOptions::default();
        let mut subtype = 0;
        let mut multirange_name: Option<(Oid, String)> = None;
        for d in defs {
            let slot = opts.slot(&d.name).ok_or_else(|| {
                PgError::new(SqlState::SYNTAX_ERROR, format!("type attribute \"{}\" not recognized", d.name))
            })?;
            if slot.replace(d).is_some() {
                return Err(conflicting_options(d));
            }
            match d.name.as_str() {
                "subtype" => subtype = resolve_tn(&env, &def_typename(d)?.0)?,
                "multirange_type_name" => {
                    let q = def_qname(d)?;
                    // A type keyword is read as a type name, which gram.y spells with the catalog's name.
                    let keyword = match q.name.as_str() {
                        "int" | "integer" => Some("int4"),
                        "smallint" => Some("int2"),
                        "bigint" => Some("int8"),
                        "real" => Some("float4"),
                        "float" => Some("float8"),
                        "decimal" | "dec" => Some("numeric"),
                        "boolean" => Some("bool"),
                        _ => None,
                    };
                    // That type is taken, which PostgreSQL says before it looks at who may create there.
                    if let (None, Some(name)) = (&q.schema, keyword) {
                        return Err(errors::type_already_exists(name, false));
                    }
                    let multi_ns = env.creation_namespace_for(q.schema.as_deref(), &q.name)?;
                    self.require_schema_create(multi_ns)?;
                    self.ensure_temp_namespace(multi_ns)?;
                    multirange_name = Some((multi_ns, q.name));
                }
                _ => {
                    def_qname(d)?;
                }
            }
        }
        if opts.subtype.is_none() {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "type attribute \"subtype\" is required"));
        }
        let sub_info = env.type_info(subtype).ok_or_else(|| errors::cache_lookup_failed("type", subtype))?;
        if sub_info.is_pseudo() {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("range subtype cannot be {}", display_name(&env, subtype)),
            ));
        }
        self.require_type_usage(subtype)?;
        let opclass = range_opclass(&env, opts.subtype_opclass, subtype)?;
        let collation = match (opts.collation, sub_info.collation) {
            (Some(_), 0) => {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    "range collation specified but subtype does not support collation",
                ));
            }
            (Some(d), _) => {
                let q = def_qname(d)?;
                env.collation_oid(q.schema.as_deref(), &q.name)?
            }
            (None, of_subtype) => of_subtype,
        };
        let canonical = match opts.canonical {
            Some(d) => self.canonical_function(&env, &def_qname(d)?, shell.as_ref(), subtype)?,
            None => 0,
        };
        let subdiff = match opts.subtype_diff {
            Some(d) => subtype_diff_function(&env, &def_qname(d)?, subtype)?,
            None => 0,
        };
        check_opclass_order(&env, opclass, subtype)?;

        let range_array = self.new_oid()?;
        let multirange = self.new_oid()?;
        let multirange_array = self.new_oid()?;
        let owner = self.current_user();
        let range = match &shell {
            Some(s) => {
                self.require_owner(&ObjectAddress::type_(s.oid))?;
                s.oid
            }
            None => self.new_oid()?,
        };
        let mut range_obj = TypeObj {
            oid: range,
            name: name.name.clone(),
            namespace: ns,
            owner,
            // The array type joins once the multirange has taken its name, as PostgreSQL does.
            array_type: 0,
            array_type_name: None,
            def: TypeDef::Range(RangeTypeDef {
                subtype,
                multirange,
                collation,
                opclass,
                canonical,
                subdiff,
                constructors: Vec::new(),
            }),
            acl: shell.as_ref().and_then(|s| s.acl.clone()),
        };
        self.put(CatalogObject::Type(range_obj.clone()))?;

        let (multi_ns, multi_name) = match multirange_name {
            Some((multi_ns, multi_name)) => {
                self.check_type_name_free(multi_ns, &multi_name)?;
                (multi_ns, multi_name)
            }
            None => {
                let generated = multirange_type_name(&name.name);
                if self.snapshot()?.user_type_in_namespace(ns, &generated).is_some() {
                    return Err(errors::type_already_exists(&generated, false)
                        .with_detail(format!(
                            "Failed while creating a multirange type for type \"{}\".",
                            name.name
                        ))
                        .with_hint(
                            "You can manually specify a multirange type name using the \"multirange_type_name\" attribute.",
                        ));
                }
                (ns, generated)
            }
        };
        let mut multi_obj = TypeObj {
            oid: multirange,
            name: multi_name.clone(),
            namespace: multi_ns,
            owner,
            array_type: 0,
            array_type_name: None,
            def: TypeDef::Multirange { range, constructors: Vec::new() },
            acl: None,
        };
        self.put(CatalogObject::Type(multi_obj.clone()))?;

        for (obj, array) in [(&mut range_obj, range_array), (&mut multi_obj, multirange_array)] {
            let snap = self.snapshot()?;
            let chosen = naming::choose_array_type_name(&snap, obj.namespace, &obj.name, &[])?;
            obj.array_type = array;
            obj.array_type_name = super::typedef::non_canonical_array_name(&obj.name, chosen);
            self.put(CatalogObject::Type(obj.clone()))?;
        }

        let (text, input) = (oids::TEXT, ArgMode::In);
        let of_range = [
            constructor(&name.name, ns, range, "range_constructor2", vec![(input, subtype); 2], false),
            constructor(
                &name.name,
                ns,
                range,
                "range_constructor3",
                vec![(input, subtype), (input, subtype), (input, text)],
                false,
            ),
        ];
        let of_multirange = [
            constructor(&multi_name, multi_ns, multirange, "multirange_constructor0", Vec::new(), true),
            constructor(&multi_name, multi_ns, multirange, "multirange_constructor1", vec![(input, range)], true),
            constructor(
                &multi_name,
                multi_ns,
                multirange,
                "multirange_constructor2",
                vec![(ArgMode::Variadic, range_array)],
                true,
            ),
        ];
        let mut range_ctors = Vec::new();
        for f in &of_range {
            range_ctors.push(self.store_function_owned(f, false, BOOTSTRAP_SUPERUSER)?);
        }
        let mut multi_ctors = Vec::new();
        for f in &of_multirange {
            multi_ctors.push(self.store_function_owned(f, false, BOOTSTRAP_SUPERUSER)?);
        }
        self.update_type(range, |t| {
            if let TypeDef::Range(r) = &mut t.def {
                r.constructors = range_ctors;
            }
            Ok(())
        })?;
        self.update_type(multirange, |t| {
            if let TypeDef::Multirange { constructors, .. } = &mut t.def {
                *constructors = multi_ctors;
            }
            Ok(())
        })?;
        self.record_created(ObjectAddress::type_(range));
        Ok(range)
    }

    /// PG `findRangeCanonicalFunction`. A canonical function is written against the shell type, which
    /// only `LANGUAGE internal` functions can name, so it is one of the builtin rules.
    fn canonical_function(&mut self, env: &CatalogEnv, name: &QName, shell: Option<&TypeObj>, subtype: Oid) -> Result<Oid> {
        let Some(shell) = shell else {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                "cannot specify a canonical function without a pre-created shell type",
            )
            .with_hint(
                "Create the type as a shell type, then create its canonicalization function, then do a full CREATE TYPE.",
            ));
        };
        let args = [shell.oid];
        let f = lookup_func_exact(env, name, &args, false)?.unwrap_or(0);
        let signature = func_signature(env, name, &args);
        if func_rettype(env, f) != shell.oid {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("range canonical function {signature} must return range type"),
            ));
        }
        check_immutable(env, f, "range canonical function", &signature)?;
        let rule = env.internal_symbol(f).and_then(pgarbor_types::range::Canonical::of_symbol);
        if rule.map(|r| r.subtype()) != Some(subtype) {
            return Err(PgError::unimplemented(LEASE, format!("range canonical function {signature}")));
        }
        Ok(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multirange_names() {
        assert_eq!(multirange_type_name("float8range"), "float8multirange");
        assert_eq!(multirange_type_name("range_of_ranges"), "multirange_of_ranges");
        assert_eq!(multirange_type_name("span"), "span_multirange");
        let long = "x".repeat(63);
        assert_eq!(multirange_type_name(&long), format!("{}_multirange", "x".repeat(52)));
        // Truncation keeps whole characters.
        let wide = "é".repeat(31);
        assert!(multirange_type_name(&wide).len() <= 63);
    }
}
