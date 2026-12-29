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
use crate::ddl::ext_operator::{def_bool, def_string, func_rettype, lookup_func_exact, lookup_func_ref, resolve_tn};
use crate::ddl::locale;
use crate::ddl::ext_run::resolve_ext_object;
use crate::ddl::ext_spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use pgarbor_types::text::collate::TextCollation;
use pgarbor_types::text::icu_rules::{self, RuleCheck};
use crate::ddl::spec::ExprRewriter;
use crate::ext::{encoding_name, encoding_number};
use crate::model::*;
use crate::ownership::Written;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::display_name;
use pgarbor_types::oids;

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

    // ---------------------------------------------------------------- collations

    /// CREATE COLLATION (`DefineCollation` + `CollationCreate`).
    pub fn create_collation(&mut self, if_not_exists: bool, name: &QName, from: Option<&QName>, defs: &[DefItem]) -> Result<Option<Oid>> {
        let env = self.env()?;
        let ns = env.creation_namespace_for(name.schema.as_deref(), &name.name)?;
        let cur = self.current_user();
        self.require_schema_create_for(cur, ns)?;
        let mut locale_el: Option<&DefItem> = None;
        let mut lccollate_el: Option<&DefItem> = None;
        let mut lcctype_el: Option<&DefItem> = None;
        let mut provider_el: Option<&DefItem> = None;
        let mut deterministic_el: Option<&DefItem> = None;
        let mut rules_el: Option<&DefItem> = None;
        let mut version_el: Option<&DefItem> = None;
        for d in defs {
            let slot = match d.name.as_str() {
                "locale" => &mut locale_el,
                "lc_collate" => &mut lccollate_el,
                "lc_ctype" => &mut lcctype_el,
                "provider" => &mut provider_el,
                "deterministic" => &mut deterministic_el,
                "rules" => &mut rules_el,
                "version" => &mut version_el,
                "from" => {
                    return Err(PgError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options")
                        .with_detail("FROM cannot be specified together with any other options."))
                }
                other => {
                    let mut e = PgError::new(SqlState::SYNTAX_ERROR, format!("collation attribute \"{other}\" not recognized"));
                    e.position = d.pos;
                    return Err(e);
                }
            };
            if slot.is_some() {
                let mut e = PgError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options");
                e.position = d.pos;
                return Err(e);
            }
            *slot = Some(d);
        }
        if locale_el.is_some() && (lccollate_el.is_some() || lcctype_el.is_some()) {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "conflicting or redundant options")
                .with_detail("LOCALE cannot be specified together with LC_COLLATE or LC_CTYPE."));
        }
        let invalid = |m: String| PgError::new(SqlState::INVALID_OBJECT_DEFINITION, m);
        let database_encoding = env.database_encoding();
        let (provider, deterministic, encoding, collate, ctype, locale, rules, mut version);
        if let Some(f) = from {
            let oid = env.collation_oid(f.schema.as_deref(), &f.name)?;
            let c = env.collation_info(oid).ok_or_else(|| errors::cache_lookup_failed("collation", oid))?;
            if c.provider == b'd' {
                return Err(invalid("collation \"default\" cannot be copied".into()));
            }
            provider = c.provider;
            deterministic = c.deterministic;
            encoding = c.encoding;
            collate = c.collate.clone();
            ctype = c.ctype.clone();
            locale = c.locale.clone();
            rules = c.icu_rules.clone();
            version = None;
        } else {
            let pstr = match provider_el {
                Some(d) => Some(def_string(d)?),
                None => None,
            };
            deterministic = match deterministic_el {
                Some(d) => def_bool(d)?,
                None => true,
            };
            let r = match rules_el {
                Some(d) => Some(def_string(d)?),
                None => None,
            };
            version = match version_el {
                Some(d) => Some(def_string(d)?),
                None => None,
            };
            provider = match pstr.as_deref().map(|s| s.to_ascii_lowercase()) {
                None => b'c',
                Some(p) if p == "builtin" => b'b',
                Some(p) if p == "icu" => b'i',
                Some(p) if p == "libc" => b'c',
                Some(_) => {
                    return Err(invalid(format!("unrecognized collation provider: {}", pstr.unwrap_or_default())));
                }
            };
            let mut cc: Option<String> = None;
            let mut ct: Option<String> = None;
            let mut lc: Option<String> = None;
            if let Some(d) = locale_el {
                let v = def_string(d)?;
                if provider == b'c' {
                    cc = Some(v.clone());
                    ct = Some(v);
                } else {
                    lc = Some(v);
                }
            }
            if let Some(d) = lccollate_el {
                cc = Some(def_string(d)?);
            }
            if let Some(d) = lcctype_el {
                ct = Some(def_string(d)?);
            }
            match provider {
                b'b' => {
                    let Some(l) = lc.clone() else {
                        return Err(invalid("parameter \"locale\" must be specified".into()));
                    };
                    let canon = locale::builtin_locale(database_encoding, &l)?;
                    lc = Some(canon.to_string());
                }
                b'c' => {
                    if cc.is_none() {
                        return Err(invalid("parameter \"lc_collate\" must be specified".into()));
                    }
                    if ct.is_none() {
                        return Err(invalid("parameter \"lc_ctype\" must be specified".into()));
                    }
                }
                _ => {
                    let Some(l) = lc.clone() else {
                        return Err(invalid("parameter \"locale\" must be specified".into()));
                    };
                    let tag = self.icu_standard_form(l)?;
                    self.check_icu_language(&tag)?;
                    lc = Some(tag);
                }
            }
            if !deterministic && provider != b'i' {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "nondeterministic collations not supported with this provider",
                ));
            }
            if r.is_some() && provider != b'i' {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "ICU rules cannot be specified unless locale provider is ICU",
                ));
            }
            encoding = match provider {
                b'b' if lc.as_deref() == Some("C") => -1,
                b'i' => -1,
                _ => database_encoding,
            };
            collate = cc;
            ctype = ct;
            locale = lc;
            rules = r;
        }
        if version.is_none() {
            version = locale::actual_collation_version(provider, collate.as_deref(), locale.as_deref());
        }
        // CollationCreate: name clash (same encoding, then the any-encoding / database-encoding shadow).
        let env = self.env()?;
        let clash = |enc: i32| -> bool {
            (ns == builtin::PG_CATALOG_NAMESPACE && env.snapshot().builtin_collations().any(|c| c.name == name.name && c.encoding == enc))
                || env.snapshot().user_collations().any(|c| c.namespace == ns && c.name == name.name && c.encoding == enc)
        };
        let enc_name = encoding_name(encoding);
        if clash(encoding) {
            let msg = if encoding == -1 {
                format!("collation \"{}\" already exists", name.name)
            } else {
                format!("collation \"{}\" for encoding \"{enc_name}\" already exists", name.name)
            };
            if if_not_exists {
                self.notice(PgError::new(SqlState::DUPLICATE_OBJECT, format!("{msg}, skipping")).with_severity(Severity::Notice));
                return Ok(None);
            }
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, msg));
        }
        let other = if encoding == -1 { database_encoding } else { -1 };
        if clash(other) {
            if if_not_exists {
                self.notice(PgError::new(SqlState::DUPLICATE_OBJECT, format!("collation \"{}\" already exists, skipping", name.name)).with_severity(Severity::Notice));
                return Ok(None);
            }
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("collation \"{}\" already exists", name.name)));
        }
        // pg_newlocale_from_collation: the libc locale must exist.
        if provider == b'c' {
            let superuser = self.current_is_superuser_ext()?;
            let (collate, ctype) = (collate.as_deref().unwrap_or_default(), ctype.as_deref().unwrap_or_default());
            if [collate, ctype].iter().all(|l| locale::libc_locale(l).is_some()) {
                locale::check_libc_encoding(self.env()?.database_encoding(), collate, ctype, superuser)?;
            }
            for l in [collate, ctype] {
                if locale::libc_locale(l).is_none() {
                    return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("could not create locale \"{l}\": No such file or directory"))
                        .with_detail(format!("The operating system could not find any locale data for the locale name \"{l}\".")));
                }
            }
        }
        // pg_newlocale_from_collation: ICU must be able to parse the rules.
        if let Some(text) = &rules {
            let locale = locale.as_deref().unwrap_or_default();
            let root = matches!(locale, "" | "und" | "root");
            match icu_rules::check(text, root) {
                RuleCheck::NoTailoring => {}
                RuleCheck::Malformed => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("could not open collator for locale \"{locale}\" with rules \"{text}\": U_INVALID_FORMAT_ERROR"),
                    ));
                }
                // Refuses the rules that comparisons could not follow.
                RuleCheck::Tailoring => drop(TextCollation::open(locale, Some(text), deterministic)?),
            }
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::Collation(Collation {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: cur,
            provider,
            deterministic,
            encoding,
            collate,
            ctype,
            locale,
            icu_rules: rules,
            version,
        }))?;
        self.record_created(ObjectAddress::new(ObjClass::Collation, oid));
        Ok(Some(oid))
    }

    /// ALTER COLLATION ... REFRESH VERSION / RENAME / OWNER / SET SCHEMA.
    pub fn alter_collation(&mut self, name: &QName, action: Option<&AlterExt>) -> Result<()> {
        let env = self.env()?;
        let oid = env.collation_oid(name.schema.as_deref(), &name.name)?;
        let addr = ObjectAddress::new(ObjClass::Collation, oid);
        match action {
            Some(a) => self.alter_ext_generic(&addr, a),
            None => {
                if oid == 100 {
                    return Err(PgError::new(SqlState::INTERNAL_ERROR, "cannot refresh version of default collation")
                        .with_hint("Use ALTER DATABASE ... REFRESH COLLATION VERSION instead."));
                }
                if self.require_owner(&addr).is_err() {
                    return Err(errors::must_be_owner("collation", &name.display()));
                }
                // The version of a builtin collation is the actual one.
                let Some(ExtObject::Collation(mut c)) = self.ext_object(oid) else {
                    self.notice(PgError::notice("version has not changed"));
                    return Ok(());
                };
                let actual = locale::actual_collation_version(c.provider, c.collate.as_deref(), c.locale.as_deref());
                match (&c.version, &actual) {
                    (Some(old), Some(new)) if old != new => {
                        self.notice(PgError::notice(format!("changing version from {old} to {new}")));
                        c.version = actual;
                        self.put_ext(ExtObject::Collation(c))
                    }
                    (Some(_), None) | (None, Some(_)) => {
                        Err(PgError::new(SqlState::INTERNAL_ERROR, "invalid collation version change"))
                    }
                    _ => {
                        self.notice(PgError::notice("version has not changed"));
                        Ok(())
                    }
                }
            }
        }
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
        let Some(ExtObject::Collation(mut c)) = self.ext_object(oid) else {
            // Built-in collations are compiled in and have no stored row to change.
            if oid < FIRST_NORMAL_OID {
                return Err(PgError::unimplemented("CAT-35", "updating a built-in collation"));
            }
            return Ok(false);
        };
        c.version = version;
        self.put_ext(ExtObject::Collation(c))?;
        Ok(true)
    }

    // ---------------------------------------------------------------- extensions

    /// ALTER EXTENSION ... SET SCHEMA: move every member that lives in a schema. All members
    /// must still be in the extension's schema.
    pub fn alter_extension_schema(&mut self, name: &str, schema: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let env = self.env()?;
        let found = env.extension_oid(name).and_then(|oid| env.snapshot().user_extension(oid).cloned());
        // Errors and the built-in plpgsql are the general path's.
        let Some(mut extension) = found else { return self.check_extension_schema(name, schema) };
        // PG `LookupCreationNamespace` checks CREATE on the destination before ownership, and even
        // when no member has to move or the extension already is there.
        let target = env.namespace_oid(schema)?;
        self.require_schema_create(target)?;
        if self.require_owner(&ObjectAddress::new(ObjClass::Extension, extension.oid)).is_err() {
            return Err(errors::must_be_owner("extension", name));
        }
        let source = extension.namespace;
        if target == source {
            return Ok(());
        }
        let refused = || PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("extension \"{name}\" does not support SET SCHEMA"));
        if !extension.relocatable {
            return Err(refused());
        }
        if extension.members.contains(&ObjectAddress::new(ObjClass::Namespace, target)) {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot move extension \"{name}\" into schema \"{schema}\" because the extension contains the schema"),
            ));
        }
        for member in extension.members.clone() {
            let env = self.env()?;
            let snap = env.snapshot();
            let current = match member.class {
                ObjClass::Type => snap.type_obj(member.oid).map(|t| t.namespace),
                ObjClass::Proc => snap.function(member.oid).map(|f| f.namespace),
                ObjClass::Relation => {
                    let relation = snap.relation(member.oid).map(|r| r.namespace);
                    relation.or_else(|| snap.sequence(member.oid).map(|s| s.namespace))
                }
                ObjClass::Operator
                | ObjClass::OpClass
                | ObjClass::OpFamily
                | ObjClass::Conversion
                | ObjClass::Collation
                | ObjClass::Statistic
                | ObjClass::TsConfig
                | ObjClass::TsDictionary
                | ObjClass::TsParser
                | ObjClass::TsTemplate => {
                    Some(self.ext_ns_owner(&member)?.0)
                }
                // PG `AlterObjectNamespace_oid` default branch: ignore object types without
                // schema-qualified names.
                _ => None,
            };
            let Some(current) = current else { continue };
            if current != source {
                let object = crate::describe::describe_existing(&env, &member)?;
                let old = snap.namespace(source).map(|n| n.name.clone()).unwrap_or_default();
                return Err(refused().with_detail(format!("{object} is not in the extension's schema \"{old}\"")));
            }
            match member.class {
                ObjClass::Type => self.set_type_schema(member.oid, target, rewriter)?,
                ObjClass::Proc => self.set_function_schema(member.oid, target, rewriter)?,
                ObjClass::Relation => self.set_relation_schema(member.oid, target, rewriter)?,
                _ => self.set_ext_schema(&member, target)?,
            }
        }
        extension.namespace = target;
        self.put_ext(ExtObject::Extension(extension))
    }

    /// `new` takes the place of `old` in what extensions own or are followed by.
    pub(crate) fn replace_dependent(&mut self, old: &ObjectAddress, new: &ObjectAddress) -> Result<()> {
        let extensions: Vec<Extension> = self
            .snapshot()?
            .user_extensions()
            .filter(|e| e.auto_dependents.contains(old) || e.members.contains(old))
            .cloned()
            .collect();
        for mut extension in extensions {
            let listed = extension.auto_dependents.iter_mut().chain(&mut extension.members);
            listed.filter(|m| *m == old).for_each(|m| *m = *new);
            self.put_ext(ExtObject::Extension(extension))?;
        }
        Ok(())
    }

    /// ALTER ... [NO] DEPENDS ON EXTENSION: dropping the extension then drops the object.
    pub fn alter_depends_on_extension(&mut self, object: &ExtObjRef, no: bool, name: &str) -> Result<()> {
        let env = self.env()?;
        let target = resolve_ext_object(&env, object, false)?
            .ok_or_else(|| PgError::internal("DEPENDS ON EXTENSION target not resolved"))?;
        match object {
            // A trigger belongs to its table's owner.
            ExtObjRef::Trigger { table, .. } => {
                let relation = env.resolve_relation(table.schema.as_deref(), &table.name)?.oid;
                self.require_owner(&ObjectAddress::relation(relation))?;
            }
            _ => match object.written() {
                Some((word, name)) => self.require_owner_of(&target, Written { word, name: &name })?,
                None => self.require_owner(&target)?,
            },
        }
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        let mut extension = match self.snapshot()?.user_extension(oid) {
            Some(e) => e.clone(),
            // A built-in extension gets a stored record to hold its dependents; `pg_extension` keeps
            // showing the built-in row.
            None => {
                let builtin = crate::builtin::EXTENSIONS
                    .iter()
                    .find(|e| e.oid == oid)
                    .ok_or_else(|| crate::errors::cache_lookup_failed("extension", oid))?;
                Extension {
                    oid,
                    name: builtin.name.to_string(),
                    owner: builtin.owner,
                    namespace: builtin.namespace,
                    relocatable: builtin.relocatable,
                    version: builtin.version.to_string(),
                    members: Vec::new(),
                    auto_dependents: Vec::new(),
                    requires: Vec::new(),
                }
            }
        };
        extension.auto_dependents.retain(|m| *m != target);
        if !no {
            extension.auto_dependents.push(target);
        }
        self.put_ext(ExtObject::Extension(extension))
    }

    /// DROP EXTENSION.
    pub fn drop_extensions(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for n in names {
            match env.extension_oid(n) {
                Some(o) => {
                    let addr = ObjectAddress::new(ObjClass::Extension, o);
                    if !addr.is_pinned() {
                        self.require_owner(&addr)?;
                    }
                    targets.push(addr);
                }
                None => {
                    if if_exists {
                        self.notice(PgError::notice(format!("extension \"{n}\" does not exist, skipping")));
                    } else {
                        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{n}\" does not exist")));
                    }
                }
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// ALTER EXTENSION name ADD|DROP object (PG `ExecAlterExtensionContentsStmt`): the caller must own
    /// the extension; membership is the extension's `members` list (the `pg_depend` deptype `e` rows).
    /// Only user extensions keep a member list, so a built-in extension has no member changes here.
    pub fn alter_extension_member(&mut self, name: &str, add: bool, object: &ExtObjRef) -> Result<()> {
        let env = self.env()?;
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        let ext_addr = ObjectAddress::new(ObjClass::Extension, oid);
        if self.require_owner(&ext_addr).is_err() {
            return Err(errors::must_be_owner("extension", name));
        }
        let addr = match resolve_ext_object(&env, object, false)? {
            Some(a) => a,
            None => return Err(PgError::internal("ALTER EXTENSION member target not resolved")),
        };
        let Some(mut ext) = env.snapshot().user_extension(oid).cloned() else {
            return Err(PgError::unimplemented("CAT-EXT-08", "ALTER EXTENSION ADD/DROP on a built-in extension"));
        };
        match addr.class {
            ObjClass::Cast => {
                let cast = env.cast_info(addr.oid).ok_or_else(|| errors::cache_lookup_failed("cast", addr.oid))?;
                self.require_cast_owner(cast.source, cast.target)?;
            }
            ObjClass::Transform => {
                let transform = env.snapshot().transform(addr.oid).ok_or_else(|| errors::cache_lookup_failed("transform", addr.oid))?;
                self.require_owner(&ObjectAddress::type_(transform.type_oid))?;
            }
            _ => self.require_owner(&addr)?,
        }
        // The array, row and multirange types created with the object follow it (PG
        // `ExecAlterExtensionContentsRecurse`). All are checked before the member list changes.
        for addr in with_subsidiary_types(&env, addr) {
            let desc = crate::describe::describe_existing(&env, &addr)?;
            let member = addr.whole();
            let current = env.snapshot().extension_member_of(&addr);
            if add {
                if let Some(other) = current {
                    let other_name = env.extension_name(other).unwrap_or_default();
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("{desc} is already a member of extension \"{other_name}\""),
                    ));
                }
                if member == ObjectAddress::new(ObjClass::Namespace, ext.namespace) {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("cannot add {desc} to extension \"{name}\" because the schema contains the extension"),
                    ));
                }
                ext.members.push(member);
            } else {
                if current != Some(oid) {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("{desc} is not a member of extension \"{name}\""),
                    ));
                }
                ext.members.retain(|m| *m != member);
            }
        }
        self.put_ext(ExtObject::Extension(ext))
    }

    /// The checks of ALTER EXTENSION name SET SCHEMA for an extension without members to move.
    pub fn check_extension_schema(&mut self, name: &str, schema: &str) -> Result<()> {
        let env = self.env()?;
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        let addr = ObjectAddress::new(ObjClass::Extension, oid);
        if self.require_owner(&addr).is_err() {
            return Err(errors::must_be_owner("extension", name));
        }
        let (namespace, relocatable) = match env.snapshot().user_extension(oid) {
            Some(e) => (e.namespace, e.relocatable),
            None => match env.snapshot().builtin_extensions().find(|e| e.oid == oid) {
                Some(e) => (e.namespace, e.relocatable),
                None => return Err(errors::cache_lookup_failed("extension", oid)),
            },
        };
        if env.namespace_oid(schema)? == namespace {
            return Ok(());
        }
        if !relocatable {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("extension \"{name}\" does not support SET SCHEMA"),
            ));
        }
        Err(PgError::unimplemented("CAT-EXT-07", "ALTER EXTENSION SET SCHEMA without an expression rewriter"))
    }
}

/// `object` followed by the types that exist because of it: a relation's row type, a range's
/// multirange, and the array type of each.
fn with_subsidiary_types(env: &CatalogEnv, object: ObjectAddress) -> Vec<ObjectAddress> {
    let mut objects = vec![object];
    let mut next = 0;
    while let Some(&current) = objects.get(next) {
        next += 1;
        let mut types = Vec::new();
        match current.class {
            ObjClass::Relation => types.extend(env.snapshot().relation(current.oid).map(|r| r.rowtype)),
            ObjClass::Type => {
                types.extend(env.type_info(current.oid).map(|t| t.array));
                types.extend(env.range_info(current.oid).map(|r| r.multirange));
            }
            _ => {}
        }
        objects.extend(types.into_iter().filter(|&t| t != 0).map(ObjectAddress::type_));
    }
    objects
}

/// `IsBinaryCoercibleWithCast`: binary-coercible, ignoring the cast OID.
fn binary_coercible_with_cast(env: &CatalogEnv, s: Oid, t: Oid) -> Result<bool> {
    pgarbor_types::cast::lookup::is_binary_coercible(env, s, t)
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::ddl::spec::{ColumnSpec, CreateRoleSpec, CreateTableSpec, NoRewrite};
    use crate::model::{Persistence, RelKind};
    use crate::search_path::SearchPath;
    use crate::testing;
    use pgarbor_types::TypeId;

    #[test]
    fn extension_cannot_adopt_its_own_schema() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 2200, owner: 10,
                version: "1".into(), relocatable: true, members: Vec::new(),
                auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let schema = ObjectAddress::new(ObjClass::Namespace, 2200);
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        let error = txn.alter_extension_member("test_ext", true, &ExtObjRef::Address(schema)).expect_err("extension's schema");
        assert_eq!(error.sqlstate.code(), "55000");
        assert!(txn.env()?.snapshot().extension_member_of(&schema).is_none());
        Ok(())
    }

    #[test]
    fn extension_membership_follows_row_and_array_types() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = CreateTableSpec {
            namespace: 2200, name: "member_table".into(), owner: 10,
            kind: RelKind::Table, persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4)], constraints: Vec::new(),
            options: Vec::new(), if_not_exists: false, inherits: Vec::new(), extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let table = env.resolve_relation(None, "member_table")?.oid;
        let (rowtype, array) = env.snapshot().relation(table).map(|r| (r.rowtype, r.array_type)).expect("table");
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 2200, owner: 10, version: "1".into(), relocatable: true,
                members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let object = ExtObjRef::Address(ObjectAddress::relation(table));
        let members = [ObjectAddress::relation(table), ObjectAddress::type_(rowtype), ObjectAddress::type_(array)];
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("test_ext", true, &object))?;
        assert!(members.iter().all(|m| env.snapshot().extension_member_of(m).is_some()));
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("test_ext", false, &object))?;
        assert!(members.iter().all(|m| env.snapshot().extension_member_of(m).is_none()));

        // A subsidiary type that is already a member refuses the whole change.
        let array_object = ExtObjRef::Address(ObjectAddress::type_(array));
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("test_ext", true, &array_object))?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        let error = txn.alter_extension_member("test_ext", true, &object).expect_err("array type is a member");
        assert_eq!(error.sqlstate.code(), "55000");
        assert!(txn.env()?.snapshot().extension_member_of(&ObjectAddress::relation(table)).is_none());
        drop(txn);

        // DROP EXTENSION takes the member and its types with it.
        let (_, dropped) = testing::run(&mut kv, &env, |t| {
            t.alter_extension_member("test_ext", false, &array_object)?;
            t.alter_extension_member("test_ext", true, &object)?;
            t.drop_extensions(false, &["test_ext".into()], false)
        })?;
        assert!(dropped.snapshot().relation(table).is_none());
        Ok(())
    }

    #[test]
    fn extension_owner_cannot_adopt_another_roles_table() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut owner = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            owner = t.create_role(&CreateRoleSpec::new("ext_owner"))?;
            Ok(())
        })?;
        let spec = CreateTableSpec {
            namespace: 2200, name: "other_table".into(), owner: 10,
            kind: RelKind::Table, persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4)], constraints: Vec::new(),
            options: Vec::new(), if_not_exists: false, inherits: Vec::new(), extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let table = env.resolve_relation(None, "other_table")?.oid;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 2200, owner, version: "1".into(), relocatable: true,
                members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let env = env.with_current_user(owner, &SearchPath::default())?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        let error = txn.alter_extension_member("test_ext", true, &ExtObjRef::Address(ObjectAddress::relation(table))).expect_err("must own member");
        assert_eq!(error.sqlstate.code(), "42501");
        assert!(txn.env()?.snapshot().extension_member_of(&ObjectAddress::relation(table)).is_none());
        Ok(())
    }

    #[test]
    fn extension_set_schema_requires_create_on_the_destination_without_members() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut owner = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            owner = t.create_role(&CreateRoleSpec::new("ext_owner"))?;
            let oid = t.new_oid()?;
            // Nothing to move, so no member move can check the destination for us.
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 11, owner, version: "1".into(), relocatable: true,
                members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let env = env.with_current_user(owner, &SearchPath::default())?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        for schema in ["public", "pg_catalog"] {
            let error = txn.alter_extension_schema("test_ext", schema, &NoRewrite).expect_err("no CREATE");
            assert_eq!(error.sqlstate.code(), "42501", "{schema}");
        }
        Ok(())
    }

    #[test]
    fn extension_set_schema_moves_ts_and_stats_and_ignores_unqualified_members() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (mut target_ns, mut parser_oid, mut cfg_oid, mut stat_oid, mut lang_oid, mut ext_oid) = (0, 0, 0, 0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            target_ns = t.create_schema("ext_dest", 10, false)?.expect("schema oid");
            let tspec = CreateTableSpec {
                namespace: 2200, name: "st_tbl".into(), owner: 10,
                kind: RelKind::Table, persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
                constraints: Vec::new(), options: Vec::new(), if_not_exists: false,
                inherits: Vec::new(), extra: Default::default(),
            };
            let table = t.create_table(&tspec)?.expect("created table").table;
            parser_oid = t.new_oid()?;
            t.put_ext(ExtObject::TsParser(crate::model::ext::TsParser {
                oid: parser_oid, name: "ext_prs".into(), namespace: 2200,
                start: 0, token: 0, end: 0, lextype: 0, headline: 0,
            }))?;
            cfg_oid = t.new_oid()?;
            t.put_ext(ExtObject::TsConfig(crate::model::ext::TsConfig {
                oid: cfg_oid, name: "ext_cfg".into(), namespace: 2200, owner: 10,
                parser: parser_oid, mappings: Default::default(),
            }))?;
            stat_oid = t.new_oid()?;
            t.put_ext(ExtObject::Statistic(crate::model::stats::StatisticExt {
                oid: stat_oid, name: "ext_stat".into(), namespace: 2200, owner: 10,
                relation: table, keys: vec![1, 2], kinds: vec![b'd'],
                exprs: Vec::new(), expr_types: Vec::new(), target: None,
            }))?;
            lang_oid = t.new_oid()?;
            t.put_ext(ExtObject::Language(crate::model::ext::Language {
                oid: lang_oid, name: "ext_lang".into(), owner: 10, is_pl: true,
                trusted: true, call_handler: 0, inline_handler: 0, validator: 0, acl: None,
            }))?;
            ext_oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid: ext_oid, name: "move_ext".into(), namespace: 2200, owner: 10,
                version: "1".into(), relocatable: true,
                members: vec![
                    ObjectAddress::new(ObjClass::TsParser, parser_oid),
                    ObjectAddress::new(ObjClass::TsConfig, cfg_oid),
                    ObjectAddress::new(ObjClass::Statistic, stat_oid),
                    ObjectAddress::new(ObjClass::Language, lang_oid),
                ],
                auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let (_, moved) = testing::run(&mut kv, &env, |t| t.alter_extension_schema("move_ext", "ext_dest", &NoRewrite))?;
        let snap = moved.snapshot();
        assert_eq!(snap.user_extension(ext_oid).map(|e| e.namespace), Some(target_ns));
        for oid in [parser_oid, cfg_oid, stat_oid] {
            let ns = match snap.data().ext.get(&oid) {
                Some(ExtObject::TsParser(p)) => p.namespace,
                Some(ExtObject::TsConfig(c)) => c.namespace,
                Some(ExtObject::Statistic(s)) => s.namespace,
                other => return Err(PgError::internal(format!("unexpected ext object: {other:?}"))),
            };
            assert_eq!(ns, target_ns, "member {oid} should move to ext_dest");
        }
        assert!(matches!(snap.data().ext.get(&lang_oid), Some(ExtObject::Language(_))));
        Ok(())
    }
}
