//! CREATE/ALTER COLLATION (`DefineCollation`, `CollationCreate`, `AlterCollation`).

use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::text::collate::TextCollation;
use pgarbor_types::text::icu_rules::{self, RuleCheck};

use crate::builtin;
use crate::ddl::ext_operator::{def_bool, def_string};
use crate::ddl::ext_spec::*;
use crate::ddl::locale;
use crate::errors;
use crate::ext::encoding_name;
use crate::model::*;
use crate::txn::CatalogTxn;

impl<'a> CatalogTxn<'a> {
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
                if let Err(e) = self.require_owner(&addr) {
                    return Err(if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE { errors::must_be_owner("collation", &name.display()) } else { e });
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
}
