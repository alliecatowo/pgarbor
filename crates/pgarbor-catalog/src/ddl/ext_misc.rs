//! CREATE/DROP CAST, CREATE/ALTER/DROP CONVERSION, CREATE/ALTER/DROP COLLATION and
//! CREATE/ALTER/DROP EXTENSION (amendment pgarbor-catalog-09). PG sources:
//! `commands/functioncmds.c` (`CreateCast`), `catalog/pg_cast.c` (`CastCreate`),
//! `commands/conversioncmds.c` (`CreateConversionCommand`), `catalog/pg_conversion.c`,
//! `commands/collationcmds.c` (`DefineCollation`, `AlterCollation`), `catalog/pg_collation.c`
//! (`CollationCreate`), `utils/adt/pg_locale.c` (`builtin_validate_locale`,
//! `get_collation_actual_version`), `commands/extension.c`, `commands/dropcmds.c`.
//!
//! Collations: comparisons under any collation are code-point order in PGArbor v1 (see
//! `docs/compatibility/KNOWN_GAPS.md`); the catalog rows, versions and validation follow PG 18.6 as
//! built in the reference container (glibc 2.41 with the C, POSIX, C.UTF-8 and en_US.UTF-8
//! locales; ICU 76 versions `153.128[.x]`).
use crate::builtin;
use crate::ddl::ext_operator::{func_rettype, lookup_func_exact, lookup_func_ref, resolve_tn};
use crate::ddl::ext_spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use crate::ext::{encoding_name, encoding_number};
use crate::model::*;
use crate::ownership::Written;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::display_name;
use pgarbor_types::oids;

#[path = "ext_collation.rs"]
mod ext_collation;
#[path = "ext_extension.rs"]
mod ext_extension;

fn typtype(env: &CatalogEnv, t: Oid) -> u8 {
    env.type_info(t).map(|i| i.typtype).unwrap_or(0)
}

/// Contrib extensions shipped in the reference container that PGArbor cannot provide.
pub(super) const CONTRIB_EXTENSIONS: &[&str] = &["adminpack", "old_snapshot"];

/// Whether `name` is a contrib extension (either unimplemented in [`CONTRIB_EXTENSIONS`] or
/// bundled in `contrib::CONTROLS`).
pub fn is_contrib_extension(name: &str) -> bool {
    CONTRIB_EXTENSIONS.contains(&name) || super::contrib::control(name).is_some()
}

impl<'a> CatalogTxn<'a> {
    // ---------------------------------------------------------------- casts

    /// CREATE CAST (`CreateCast` + `CastCreate`).
    pub fn create_cast(
        &mut self,
        source: &pgarbor_types::names::TypeName,
        target: &pgarbor_types::names::TypeName,
        func: Option<&FuncRef>,
        inout: bool,
        context: u8,
    ) -> Result<Oid> {
        let env = self.env()?;
        let s = resolve_tn(&env, source)?;
        let t = resolve_tn(&env, target)?;
        let (st, tt) = (typtype(&env, s), typtype(&env, t));
        if st == b'p' {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("source data type {} is a pseudo-type", source.grammar_text())));
        }
        if tt == b'p' {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("target data type {} is a pseudo-type", target.grammar_text())));
        }
        self.require_cast_owner(s, t)?;
        self.require_type_usage(s)?;
        self.require_type_usage(t)?;
        if st == b'd' {
            self.notice(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, "cast will be ignored because the source data type is a domain")
                    .with_severity(Severity::Warning),
            );
        } else if tt == b'd' {
            self.notice(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, "cast will be ignored because the target data type is a domain")
                    .with_severity(Severity::Warning),
            );
        }
        let invalid = |m: &str| Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, m.to_string()));
        let (method, funcid, nargs) = if let Some(f) = func {
            let fid = lookup_func_ref(&env, f)?;
            let (args, ret, kind, retset) = match pgarbor_types::catalog_data::builtin_proc(fid) {
                Some(p) => (p.arg_types.to_vec(), p.ret, p.kind, p.retset),
                None => match env.snapshot().function(fid) {
                    Some(u) => (u.in_arg_types(), u.ret, u.kind.to_types(), u.retset),
                    None => return Err(errors::cache_lookup_failed("function", fid)),
                },
            };
            let n = args.len();
            if !(1..=3).contains(&n) {
                return invalid("cast function must take one to three arguments");
            }
            if !binary_coercible_with_cast(&env, s, args[0])? {
                return invalid("argument of cast function must match or be binary-coercible from source data type");
            }
            if n > 1 && args[1] != oids::INT4 {
                return invalid("second argument of cast function must be type integer");
            }
            if n > 2 && args[2] != oids::BOOL {
                return invalid("third argument of cast function must be type boolean");
            }
            if !binary_coercible_with_cast(&env, ret, t)? {
                return invalid("return data type of cast function must match or be binary-coercible to target data type");
            }
            if kind != pgarbor_types::catalog_data::ProcKind::Function {
                return invalid("cast function must be a normal function");
            }
            if retset {
                return invalid("cast function must not return a set");
            }
            (b'f', fid, n)
        } else if inout {
            (b'i', 0, 0)
        } else {
            (b'b', 0, 0)
        };
        if method == b'b' {
            if !self.current_is_superuser_ext()? {
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser to create a cast WITHOUT FUNCTION"));
            }
            let (si, ti) = (env.type_info(s), env.type_info(t));
            let phys = |i: &Option<pgarbor_types::registry::TypeInfo>| i.as_ref().map(|i| (i.len, i.byval, i.align));
            if phys(&si) != phys(&ti) {
                return invalid("source and target data types are not physically compatible");
            }
            if st == b'c' || tt == b'c' {
                return invalid("composite data types are not binary-compatible");
            }
            if pgarbor_types::registry::element_type_of(&env, s).is_some()
                || pgarbor_types::registry::element_type_of(&env, t).is_some()
            {
                return invalid("array data types are not binary-compatible");
            }
            if st == b'r' || tt == b'r' || st == b'm' || tt == b'm' {
                return invalid("range data types are not binary-compatible");
            }
            if st == b'e' || tt == b'e' {
                return invalid("enum data types are not binary-compatible");
            }
            if st == b'd' || tt == b'd' {
                return invalid("domain data types must not be marked binary-compatible");
            }
        }
        if s == t && nargs < 2 {
            return invalid("source data type and target data type are the same");
        }
        if env.find_cast(s, t).is_some() {
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("cast from type {} to type {} already exists", display_name(&env, s), display_name(&env, t)),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::Cast(CastDef { oid, source: s, target: t, func: funcid, context, method }))?;
        self.record_created(ObjectAddress::new(ObjClass::Cast, oid));
        Ok(oid)
    }

    /// DROP CAST.
    pub fn drop_cast(
        &mut self,
        if_exists: bool,
        source: &pgarbor_types::names::TypeName,
        target: &pgarbor_types::names::TypeName,
        cascade: bool,
    ) -> Result<()> {
        let env = self.env()?;
        let resolve = |tn: &pgarbor_types::names::TypeName| -> Result<Option<Oid>> {
            match resolve_tn(&env, tn) {
                Ok(o) => Ok(Some(o)),
                Err(e) if if_exists && e.sqlstate == SqlState::UNDEFINED_OBJECT => Ok(None),
                Err(e) => Err(e),
            }
        };
        // A type of a missing schema is reported as that (PG `type_in_list_does_not_exist_skipping`).
        for tn in [source, target] {
            match resolve_tn(&env, tn) {
                Err(e) if if_exists && e.sqlstate == SqlState::INVALID_SCHEMA_NAME => {
                    self.notice(PgError::notice(format!("{}, skipping", e.message)));
                    return Ok(());
                }
                _ => {}
            }
        }
        let Some(s) = resolve(source)? else {
            self.notice(PgError::notice(format!("type \"{}\" does not exist, skipping", source.grammar_text())));
            return Ok(());
        };
        let Some(t) = resolve(target)? else {
            self.notice(PgError::notice(format!("type \"{}\" does not exist, skipping", target.grammar_text())));
            return Ok(());
        };
        let Some(cast) = env.find_cast(s, t) else {
            if if_exists {
                let (sn, tn) = (source.grammar_text(), target.grammar_text());
                self.notice(PgError::notice(format!("cast from type {sn} to type {tn} does not exist, skipping")));
                return Ok(());
            }
            let (sn, tn) = (display_name(&env, s), display_name(&env, t));
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("cast from type {sn} to type {tn} does not exist")));
        };
        let addr = ObjectAddress::new(ObjClass::Cast, cast.oid);
        if !addr.is_pinned() {
            self.require_cast_owner(s, t)?;
        }
        self.drop_objects(&[addr], if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    // ---------------------------------------------------------------- conversions

    /// CREATE [DEFAULT] CONVERSION.
    pub fn create_conversion(
        &mut self,
        is_default: bool,
        name: &QName,
        for_enc: &str,
        to_enc: &str,
        func: &QName,
    ) -> Result<Oid> {
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        let cur = self.current_user();
        self.require_schema_create_for(cur, ns)?;
        let from = encoding_number(for_enc);
        if from < 0 {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("source encoding \"{for_enc}\" does not exist")));
        }
        let to = encoding_number(to_enc);
        if to < 0 {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("destination encoding \"{to_enc}\" does not exist")));
        }
        if from == 0 || to == 0 {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                "encoding conversion to or from \"SQL_ASCII\" is not supported",
            ));
        }
        let args = [oids::INT4, oids::INT4, oids::CSTRING, oids::INTERNAL, oids::INT4, oids::BOOL];
        let f = lookup_func_exact(&env, func, &args, false)?.unwrap_or(0);
        if func_rettype(&env, f) != oids::INT4 {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("encoding conversion function {} must return type integer", func.display()),
            ));
        }
        self.require_function_execute(f)?;
        // The function is called with an empty string; the builtin conversion procs check their
        // encoding pair first (`check_encoding_conversion_args`).
        if pgarbor_types::catalog_data::builtin_proc(f).is_some() {
            let pairs: Vec<(i32, i32)> =
                builtin::ext_rows::CONVERSIONS.iter().filter(|c| c.4 == f).map(|c| (c.2, c.3)).collect();
            if !pairs.is_empty() && !pairs.contains(&(from, to)) {
                let srcs: Vec<i32> = pairs.iter().map(|p| p.0).collect();
                let dsts: Vec<i32> = pairs.iter().map(|p| p.1).collect();
                if !srcs.contains(&from) && srcs.iter().all(|s| *s == srcs[0]) {
                    return Err(PgError::internal(format!(
                        "expected source encoding \"{}\", but got \"{}\"",
                        encoding_name(srcs[0]),
                        encoding_name(from)
                    )));
                }
                if !dsts.contains(&to) && dsts.iter().all(|d| *d == dsts[0]) {
                    return Err(PgError::internal(format!(
                        "expected destination encoding \"{}\", but got \"{}\"",
                        encoding_name(dsts[0]),
                        encoding_name(to)
                    )));
                }
            }
        } else {
            return Err(PgError::unimplemented("CAT-EXT-04", "calling a user-defined encoding conversion function"));
        }
        // ConversionCreate.
        if env.all_conversions().iter().any(|c| c.namespace == ns && c.name == name.name) {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("conversion \"{}\" already exists", name.name)));
        }
        if is_default
            && env.all_conversions().iter().any(|c| c.namespace == ns && c.for_encoding == from && c.to_encoding == to && c.is_default)
        {
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("default conversion for {} to {} already exists", encoding_name(from), encoding_name(to)),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::Conversion(Conversion {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: cur,
            for_encoding: from,
            to_encoding: to,
            proc: f,
            is_default,
        }))?;
        self.record_created(ObjectAddress::new(ObjClass::Conversion, oid));
        Ok(oid)
    }

    pub(crate) fn conversion_addr(&mut self, name: &QName) -> Result<ObjectAddress> {
        let env = self.env()?;
        match env.lookup_conversion(name.schema.as_deref(), &name.name)? {
            Some(o) => Ok(ObjectAddress::new(ObjClass::Conversion, o)),
            None => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("conversion \"{}\" does not exist", name.display()))),
        }
    }

    /// DROP CONVERSION / DROP COLLATION (simple named objects of one schema).
    pub(crate) fn drop_named_ext(&mut self, class: ObjClass, word: &str, if_exists: bool, names: &[QName], cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for n in names {
            if let Some(s) = &n.schema
                && env.explicit_namespace(s).is_none() {
                    if if_exists {
                        self.notice(PgError::notice(format!("schema \"{s}\" does not exist, skipping")));
                        continue;
                    }
                    return Err(errors::schema_does_not_exist(s));
                }
            let found = match class {
                ObjClass::Conversion => env.lookup_conversion(n.schema.as_deref(), &n.name)?,
                _ => match env.collation_oid(n.schema.as_deref(), &n.name) {
                    Err(e) if e.sqlstate == SqlState::UNDEFINED_OBJECT => None,
                    found => Some(found?),
                },
            };
            match found {
                Some(o) => {
                    let addr = ObjectAddress::new(class, o);
                    self.require_drop(&addr, Written::as_named(&n.display()))?;
                    targets.push(addr);
                }
                None => {
                    if if_exists {
                        self.notice(PgError::notice(format!("{word} \"{}\" does not exist, skipping", n.display())));
                    } else if class == ObjClass::Collation {
                        return Err(errors::collation_does_not_exist(&n.display(), env.database_encoding()));
                    } else {
                        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("{word} \"{}\" does not exist", n.display())));
                    }
                }
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// A table or materialized view whose `pg_class` row a superuser's `UPDATE` changes; `None` when it is gone.
    fn updated_class(&mut self, oid: Oid) -> Result<Option<Relation>> {
        let snap = self.snapshot()?;
        if let Some(rel) = snap.relation(oid).filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView)) {
            return Ok(Some(rel.clone()));
        }
        match snap.class_identity(oid) {
            None => Ok(None),
            Some(_) => Err(PgError::unimplemented("CAT-35", "updating the pg_class row of a system catalog, or of anything but a table")),
        }
    }

    /// A superuser's `UPDATE pg_class SET reloptions`, which checks nothing. `false` when the relation is gone.
    pub fn replace_relation_options(&mut self, oid: Oid, options: Vec<String>) -> Result<bool> {
        let Some(rel) = self.updated_class(oid)? else { return Ok(false) };
        // Those of the TOAST table are in its own row.
        let of_toast = rel.options.into_iter().filter(|o| o.starts_with("toast."));
        let all: Vec<String> = options.into_iter().chain(of_toast).collect();
        self.update_relation(oid, |r| {
            r.options = all;
            Ok(())
        })?;
        Ok(true)
    }

    /// A superuser's `UPDATE pg_attribute SET attoptions`, which changes the version of the attribute as well:
    /// without one it is as if made before attribute versions. `false` when the attribute is gone.
    pub fn replace_column_options(&mut self, table: Oid, attnum: i16, options: Vec<String>) -> Result<bool> {
        let snap = self.snapshot()?;
        let Some(rel) = snap.relation(table) else {
            return match snap.class_identity(table) {
                None => Ok(false),
                Some(_) => Err(PgError::unimplemented("CAT-35", "updating the options of a column of a system catalog")),
            };
        };
        if rel.column(attnum).is_none() {
            return Ok(false);
        }
        let prefix = format!("{}=", crate::model::relation::ATTRIBUTE_VERSION_OPTION);
        let (version, options): (Vec<String>, Vec<String>) = options.into_iter().partition(|o| o.starts_with(&prefix));
        let version = match version.first() {
            None => 0,
            Some(option) => option[prefix.len()..].parse().map_err(|_| {
                PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for attribute version: \"{option}\""))
            })?,
        };
        self.update_relation(table, |r| {
            if let Some(column) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                (column.version, column.options) = (version, options);
            }
            Ok(())
        })?;
        Ok(true)
    }

    /// A superuser's `UPDATE pg_class` of the size of a table. `false` when it is gone.
    pub fn replace_relation_size(&mut self, oid: Oid, set: impl FnOnce(&mut RelationStats)) -> Result<bool> {
        if self.updated_class(oid)?.is_none() {
            return Ok(false);
        }
        self.update_stats(oid, set)?;
        Ok(true)
    }

    /// A superuser's `UPDATE pg_collation SET collversion`. `false` when the collation is gone.
    pub fn set_collation_version(&mut self, oid: Oid, version: Option<String>) -> Result<bool> {
        let mut c = match self.ext_object(oid) {
            Some(ExtObject::Collation(c)) => c,
            None if oid < FIRST_NORMAL_OID => {
                let Some(i) = self.env()?.collation_info(oid) else { return Ok(false) };
                super::ext_opclass::collation_from_info(i)
            }
            _ => return Ok(false),
        };
        c.version = version;
        self.put_ext(ExtObject::Collation(c))?;
        Ok(true)
    }
}

/// `IsBinaryCoercibleWithCast`: binary-coercible, ignoring the cast OID.
fn binary_coercible_with_cast(env: &CatalogEnv, s: Oid, t: Oid) -> Result<bool> {
    pgarbor_types::cast::lookup::is_binary_coercible(env, s, t)
}

#[cfg(test)]
use crate::ddl::locale;
#[cfg(test)]
#[path = "ext_misc_tests.rs"]
mod builtin_ext_tests;
