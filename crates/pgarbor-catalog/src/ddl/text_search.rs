//! Text-search dictionaries and configurations: the pinned builtin objects, name lookup,
//! transactional DDL, and the runtime dictionaries `pgarbor_types::tslex` builds from them.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::tslex::{self, Analyzer, DictOption, Dictionary, OptionValue, Template};

use crate::acl::RoleGraph;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};
use crate::ddl::ext_spec::{AlterExt, ExtDdl, QName, TsArg, TsMapping, TsOptionValue};
use crate::ddl::spec::{ExprRewriter, NameChange};
use crate::env::CatalogEnv;
use crate::model::ext::{TsConfig, TsDict};
use crate::model::{DropBehavior, ExtObject, ObjClass, ObjectAddress};
use crate::stored_names::NameUse;
use crate::txn::CatalogTxn;

const DEFAULT_PARSER: Oid = 3722;
const SIMPLE_DICTIONARY: Oid = 3765;
const SIMPLE_CONFIG: Oid = 3748;
/// `(oid, name, template, init function, lexize function)` of `pg_ts_template`.
pub(crate) const TEMPLATES: [(Oid, &str, Template, Oid, Oid); 5] = [
    (3727, "simple", Template::Simple, 3725, 3726),
    (3730, "synonym", Template::Synonym, 3728, 3729),
    (3733, "ispell", Template::Ispell, 3731, 3732),
    (3742, "thesaurus", Template::Thesaurus, 3740, 3741),
    (13234, "snowball", Template::Snowball, 13232, 13233),
];
const FIRST_SNOWBALL_DICT: Oid = 13235;
const ENGLISH_DICTIONARY: Oid = 13247;

// The pinned PG initialization sequence (snowball_create.pl / snowball.sql.in). Each
// language creates a dictionary, then a configuration. This order defines their OIDs.
const LANGUAGES: &[&str] = &[
    "arabic",
    "armenian",
    "basque",
    "catalan",
    "danish",
    "dutch",
    "english",
    "estonian",
    "finnish",
    "french",
    "german",
    "greek",
    "hindi",
    "hungarian",
    "indonesian",
    "irish",
    "italian",
    "lithuanian",
    "nepali",
    "norwegian",
    "portuguese",
    "romanian",
    "russian",
    "serbian",
    "spanish",
    "swedish",
    "tamil",
    "turkish",
    "yiddish",
];
const STOPWORDS: &[&str] = &[
    "danish",
    "dutch",
    "english",
    "finnish",
    "french",
    "german",
    "hungarian",
    "italian",
    "nepali",
    "norwegian",
    "portuguese",
    "russian",
    "spanish",
    "swedish",
    "turkish",
];

fn snowball_languages() -> impl Iterator<Item = (Oid, &'static str)> {
    LANGUAGES
        .iter()
        .copied()
        .enumerate()
        .map(|(i, name)| (FIRST_SNOWBALL_DICT + 2 * i as Oid, name))
}

fn builtin_dictionaries() -> impl Iterator<Item = TsDict> {
    let make = |oid, name: String, template, options| TsDict {
        oid,
        name,
        namespace: PG_CATALOG_NAMESPACE,
        owner: BOOTSTRAP_SUPERUSER,
        template,
        options,
    };
    std::iter::once(make(SIMPLE_DICTIONARY, "simple".into(), 3727, None)).chain(snowball_languages().map(
        move |(oid, name)| {
            let mut options = format!("language = '{name}'");
            if STOPWORDS.contains(&name) {
                options.push_str(&format!(", stopwords = '{name}'"));
            }
            make(oid, format!("{name}_stem"), 13234, Some(options))
        },
    ))
}

pub(crate) const DEFAULT_PARSER_ROW: (Oid, &str, [Oid; 5]) =
    (DEFAULT_PARSER, "default", [3717, 3718, 3719, 3720, 3721]);

fn builtin_configs() -> impl Iterator<Item = TsConfig> {
    let make = |oid, name: &str, ascii, nonascii| {
        let mappings = (1..=11)
            .chain(15..=22)
            .map(|token| {
                let dict = match token {
                    1 | 11 | 16 => ascii,
                    2 | 10 | 17 => nonascii,
                    _ => SIMPLE_DICTIONARY,
                };
                (token, vec![dict])
            })
            .collect();
        TsConfig {
            oid,
            name: name.to_owned(),
            namespace: PG_CATALOG_NAMESPACE,
            owner: BOOTSTRAP_SUPERUSER,
            parser: DEFAULT_PARSER,
            mappings,
        }
    };
    std::iter::once(make(SIMPLE_CONFIG, "simple", SIMPLE_DICTIONARY, SIMPLE_DICTIONARY)).chain(
        snowball_languages().map(move |(dict, name)| {
            let ascii = if matches!(name, "hindi" | "russian") {
                ENGLISH_DICTIONARY
            } else {
                dict
            };
            make(dict + 1, name, ascii, dict)
        }),
    )
}

impl CatalogEnv {
    fn user_ts_configs(&self) -> impl Iterator<Item = &TsConfig> {
        self.snapshot().data().ext.values().filter_map(|obj| match obj {
            ExtObject::TsConfig(c) => Some(c),
            _ => None,
        })
    }

    /// Builtin and transaction-visible configurations, with their ordered mapping chains.
    pub fn ts_configs(&self) -> impl Iterator<Item = TsConfig> + '_ {
        builtin_configs().chain(self.user_ts_configs().cloned())
    }

    pub fn ts_config_by_oid(&self, oid: Oid) -> Option<TsConfig> {
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_configs().find(|c| c.oid == oid);
        }
        match self.snapshot().data().ext.get(&oid) {
            Some(ExtObject::TsConfig(c)) => Some(c.clone()),
            _ => None,
        }
    }

    pub(crate) fn ts_config_in_namespace(&self, ns: Oid, name: &str) -> Option<TsConfig> {
        if ns == PG_CATALOG_NAMESPACE {
            if let Some(builtin) = builtin_configs().find(|c| c.name == name) {
                return Some(builtin);
            }
        }
        self.user_ts_configs()
            .find(|c| c.namespace == ns && c.name == name)
            .cloned()
    }

    /// The text search object an unqualified `name` means in the stored text being re-bound.
    /// `identity` gives the namespace and name of a recorded dependency.
    fn stored_ts_object(
        &self,
        class: ObjClass,
        name: &str,
        kind: NameUse,
        identity: impl Fn(Oid) -> Option<(Oid, String)>,
    ) -> Result<Option<Oid>> {
        let Some(deps) = self.stored_deps(class) else { return Ok(None) };
        let found = deps
            .into_iter()
            .filter_map(|oid| identity(oid).filter(|(_, n)| n == name).map(|(ns, _)| (oid, ns)))
            .collect();
        self.unique_stored(name, found, kind)
    }

    /// Namespaces searched for an unqualified text search object. In stored text that is `pg_catalog`,
    /// then the session's path for definitions stored before these dependencies were recorded.
    fn ts_search_path(&self) -> impl Iterator<Item = &Oid> {
        self.path().effective.iter().chain(&self.session_path().effective)
    }

    /// Qualified name or first match on the non-relation search path.
    pub fn lookup_ts_config(&self, name: &QName) -> Result<Option<TsConfig>> {
        if let Some(schema) = &name.schema {
            let ns = self.explicit_namespace_oid(schema)?;
            self.check_ts_schema_usage(ns)?;
            return Ok(self.ts_config_in_namespace(ns, &name.name));
        }
        let recorded = self.stored_ts_object(ObjClass::TsConfig, &name.name, NameUse::TsConfig, |oid| {
            self.ts_config_by_oid(oid).map(|c| (c.namespace, c.name))
        })?;
        if let Some(oid) = recorded {
            return Ok(self.ts_config_by_oid(oid));
        }
        for ns in self.ts_search_path() {
            if self.has_ts_schema_usage(*ns)? {
                if let Some(config) = self.ts_config_in_namespace(*ns, &name.name) {
                    return Ok(Some(config));
                }
            }
        }
        Ok(None)
    }

    /// Builtin and transaction-visible dictionaries.
    pub fn ts_dicts(&self) -> impl Iterator<Item = TsDict> + '_ {
        builtin_dictionaries().chain(self.snapshot().data().ext.values().filter_map(|obj| match obj {
            ExtObject::TsDict(d) => Some(d.clone()),
            _ => None,
        }))
    }

    pub fn ts_dict_by_oid(&self, oid: Oid) -> Option<TsDict> {
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_dictionaries().find(|d| d.oid == oid);
        }
        match self.snapshot().data().ext.get(&oid) {
            Some(ExtObject::TsDict(d)) => Some(d.clone()),
            _ => None,
        }
    }

    pub(crate) fn ts_dict_in_namespace(&self, ns: Oid, name: &str) -> Option<TsDict> {
        self.ts_dicts().find(|d| d.namespace == ns && d.name == name)
    }

    /// Qualified name or first match on the non-relation search path.
    pub fn lookup_ts_dict(&self, name: &QName) -> Result<Option<TsDict>> {
        if let Some(schema) = &name.schema {
            let ns = self.explicit_namespace_oid(schema)?;
            self.check_ts_schema_usage(ns)?;
            return Ok(self.ts_dict_in_namespace(ns, &name.name));
        }
        let recorded = self.stored_ts_object(ObjClass::TsDictionary, &name.name, NameUse::TsDict, |oid| {
            self.ts_dict_by_oid(oid).map(|d| (d.namespace, d.name))
        })?;
        if let Some(oid) = recorded {
            return Ok(self.ts_dict_by_oid(oid));
        }
        for ns in self.ts_search_path() {
            if self.has_ts_schema_usage(*ns)? {
                if let Some(dict) = self.ts_dict_in_namespace(*ns, &name.name) {
                    return Ok(Some(dict));
                }
            }
        }
        Ok(None)
    }

    /// Like [`Self::lookup_ts_dict`], but a missing dictionary is an error.
    pub fn resolve_ts_dict(&self, name: &QName) -> Result<TsDict> {
        self.lookup_ts_dict(name)?.ok_or_else(|| missing("dictionary", name))
    }

    pub fn ts_config_is_visible(&self, oid: Oid) -> Result<bool> {
        let Some(config) = self.ts_config_by_oid(oid) else { return Ok(false) };
        let first = self.lookup_ts_config(&QName::new(None, config.name))?;
        Ok(first.is_some_and(|found| found.oid == oid))
    }

    pub fn ts_dict_is_visible(&self, oid: Oid) -> Result<bool> {
        let Some(dict) = self.ts_dict_by_oid(oid) else { return Ok(false) };
        let first = self.lookup_ts_dict(&QName::new(None, dict.name))?;
        Ok(first.is_some_and(|found| found.oid == oid))
    }

    /// `name`, schema-qualified unless visible, with identifier quoting.
    pub fn ts_display_name(&self, namespace: Oid, name: &str, visible: bool) -> Result<String> {
        self.qualified_if_invisible(namespace, name, visible)
    }

    /// The initialized dictionary of a `pg_ts_dict` row.
    pub fn ts_dictionary(&self, oid: Oid) -> Result<Arc<Dictionary>> {
        let dict = self.ts_dict_by_oid(oid).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("cache lookup failed for text search dictionary {oid}"))
        })?;
        let options = match &dict.options {
            Some(text) => tslex::deserialize_options(text)?,
            None => Vec::new(),
        };
        self.build_ts_dictionary(dict.template, &options)
    }

    /// Run a template's init function. Initialized dictionaries depend only on their options
    /// (and the embedded files), so they are shared; a thesaurus also depends on what its
    /// subdictionary's name resolves to and is built each time.
    fn build_ts_dictionary(&self, template: Oid, options: &[DictOption]) -> Result<Arc<Dictionary>> {
        static CACHE: Mutex<Option<HashMap<String, Arc<Dictionary>>>> = Mutex::new(None);
        const MAX_CACHED: usize = 256;
        let kind = TEMPLATES.iter().find(|t| t.0 == template).map(|t| t.2).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("cache lookup failed for text search template {template}"))
        })?;
        let key = format!("{template} {options:?}");
        if let Some(found) = CACHE.lock().ok().and_then(|cache| cache.as_ref()?.get(&key).cloned()) {
            return Ok(found);
        }
        let built = Arc::new(Dictionary::build(kind, options, &|name| {
            let dict = self.resolve_ts_dict(&qualified_name(name)?)?;
            if TEMPLATES.iter().any(|t| t.0 == dict.template && t.2 == Template::Thesaurus) {
                return Err(PgError::unimplemented("CAT-EXT-TS", "a thesaurus as subdictionary of a thesaurus"));
            }
            let options = match &dict.options {
                Some(text) => tslex::deserialize_options(text)?,
                None => Vec::new(),
            };
            let kind = TEMPLATES.iter().find(|t| t.0 == dict.template).map(|t| t.2);
            let kind = kind.ok_or_else(|| PgError::internal("unknown text search template"))?;
            Dictionary::build(kind, &options, &|_| Err(PgError::internal("unexpected subdictionary")))
        })?);
        if kind != Template::Thesaurus {
            if let Ok(mut cache) = CACHE.lock() {
                let cache = cache.get_or_insert_with(HashMap::new);
                if cache.len() < MAX_CACHED {
                    cache.insert(key, built.clone());
                }
            }
        }
        Ok(built)
    }

    /// The lexeme pipeline of a configuration.
    pub fn ts_analyzer(&self, config: Oid) -> Result<Analyzer> {
        let config = self.ts_config_by_oid(config).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("cache lookup failed for text search configuration {config}"))
        })?;
        if config.parser != DEFAULT_PARSER {
            return Err(PgError::unimplemented("CAT-EXT-TS", "custom text search parsers"));
        }
        let mut built: BTreeMap<Oid, Arc<Dictionary>> = BTreeMap::new();
        let mut analyzer = Analyzer { ctype: TypeEnv::database_text(self).ctype, ..Analyzer::default() };
        for (token, chain) in &config.mappings {
            let mut dictionaries = Vec::with_capacity(chain.len());
            for oid in chain {
                let dictionary = match built.get(oid) {
                    Some(found) => found.clone(),
                    None => {
                        let dictionary = self.ts_dictionary(*oid)?;
                        built.insert(*oid, dictionary.clone());
                        dictionary
                    }
                };
                dictionaries.push(dictionary);
            }
            analyzer.chains.insert(*token, dictionaries);
        }
        Ok(analyzer)
    }

    fn check_ts_schema_usage(&self, ns: Oid) -> Result<()> {
        if self.has_ts_schema_usage(ns)? {
            return Ok(());
        }
        let schema = self
            .snapshot()
            .namespace(ns)
            .ok_or_else(|| crate::errors::cache_lookup_failed("schema", ns))?;
        Err(crate::errors::permission_denied_for("schema", &schema.name))
    }

    fn has_ts_schema_usage(&self, ns: Oid) -> Result<bool> {
        let Some(schema) = self.snapshot().namespace(ns) else {
            return Ok(false);
        };
        let graph = crate::acl::RoleGraph::build(self.snapshot(), self.database())?;
        let acl = crate::acl::effective_acl(crate::acl::AclObject::Schema, schema.owner, schema.acl.as_ref())?;
        crate::acl::has_privilege(
            &graph,
            self.current_user(),
            schema.owner,
            &acl,
            crate::model::acl_mode::USAGE,
        )
    }

    fn ts_builtin_namespace(&self, name: &QName) -> Result<bool> {
        if let Some(schema) = &name.schema {
            let ns = self.explicit_namespace_oid(schema)?;
            self.check_ts_schema_usage(ns)?;
            return Ok(ns == PG_CATALOG_NAMESPACE);
        }
        self.has_ts_schema_usage(PG_CATALOG_NAMESPACE)
    }

    fn resolve_ts_parser(&self, name: &QName) -> Result<Oid> {
        if self.ts_builtin_namespace(name)? && name.name == "default" {
            return Ok(DEFAULT_PARSER);
        }
        Err(missing("parser", name))
    }

    /// Check a `default_text_search_config` value and return its schema-qualified form.
    pub fn ts_config_setting(&self, value: &str) -> Result<String> {
        let found = qualified_name(value).and_then(|name| self.lookup_ts_config(&name));
        let Ok(Some(config)) = found else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"default_text_search_config\": \"{value}\""),
            ));
        };
        let schema = self
            .snapshot()
            .namespace(config.namespace)
            .ok_or_else(|| crate::errors::cache_lookup_failed("schema", config.namespace))?;
        let quote = pgarbor_types::text::format::quote_identifier;
        Ok(format!("{}.{}", quote(&schema.name)?, quote(&config.name)?))
    }

    /// Resolve the parser a function argument names.
    pub fn check_ts_parser_name(&self, name: &str) -> Result<()> {
        self.resolve_ts_parser(&qualified_name(name)?).map(|_| ())
    }

    fn resolve_ts_template(&self, name: &QName) -> Result<Oid> {
        if self.ts_builtin_namespace(name)? {
            if let Some(t) = TEMPLATES.iter().find(|t| t.1 == name.name) {
                return Ok(t.0);
            }
        }
        Err(missing("template", name))
    }
}

/// A dotted name written as a definition value (`stringToQualifiedNameList`).
fn qualified_name(text: &str) -> Result<QName> {
    let mut parts = crate::typeenv::split_qualified(text, pgarbor_types::text::encoding::UTF8)
        .ok_or_else(|| PgError::new(SqlState::INVALID_NAME, "invalid name syntax"))?;
    let name = parts.pop().ok_or_else(|| PgError::new(SqlState::INVALID_NAME, "invalid name syntax"))?;
    match parts.len() {
        0 => Ok(QName::new(None, name)),
        1 => Ok(QName::new(parts.pop(), name)),
        _ => Err(PgError::unimplemented("CAT-EXT-TS", "three-part text search names")),
    }
}

/// The options of a definition list, as the template reads them.
fn options_of(defs: &[(String, Option<TsArg>)]) -> Vec<DictOption> {
    defs.iter()
        .map(|(name, value)| DictOption {
            name: name.clone(),
            value: value.as_ref().map(|value| match value {
                TsArg::Name(n) => OptionValue::Text(n.display()),
                TsArg::Text(s) => OptionValue::Text(s.clone()),
                TsArg::Number(n) => OptionValue::Number(n.clone()),
            }),
        })
        .collect()
}

fn serialize(options: &[DictOption]) -> Result<Option<String>> {
    tslex::serialize_options(options, pgarbor_types::text::format::quote_identifier)
}

fn missing(kind: &str, name: &QName) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("text search {kind} \"{}\" does not exist", name.display()),
    )
}

fn address(oid: Oid) -> ObjectAddress {
    ObjectAddress::new(ObjClass::TsConfig, oid)
}

fn duplicate(index: &str, table: &str, detail: String) -> PgError {
    PgError::new(
        SqlState::UNIQUE_VIOLATION,
        format!("duplicate key value violates unique constraint \"{index}\""),
    )
    .with_detail(detail)
    .with_table("pg_catalog", table)
    .with_constraint(index)
}

fn token_ids(parser: Oid, tokens: &[String]) -> Result<Vec<(&str, i32)>> {
    if parser != DEFAULT_PARSER {
        return Err(PgError::unimplemented(
            "CAT-EXT-TS",
            "custom text search parser token types",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut ids = Vec::new();
    for name in tokens {
        if seen.insert(name) {
            let id = tslex::TOKEN_TYPES
                .iter()
                .position(|(alias, _)| *alias == name)
                .ok_or_else(|| {
                    PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("token type \"{name}\" does not exist"),
                    )
                })?
                + 1;
            ids.push((name.as_str(), id as i32));
        }
    }
    Ok(ids)
}

impl CatalogTxn<'_> {
    pub fn create_ts_config(&mut self, name: &QName, defs: &[(String, TsOptionValue)]) -> Result<()> {
        let env = self.env()?;
        let ns = match &name.schema {
            Some(schema) => env.explicit_namespace_oid(schema)?,
            None => env.creation_namespace()?,
        };
        self.require_schema_create(ns)?;

        let mut parser = None;
        let mut copy = None;
        for (opt, value) in defs {
            if !matches!(opt.as_str(), "parser" | "copy") {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("text search configuration parameter \"{opt}\" not recognized"),
                ));
            }
            let value = match value {
                TsOptionValue::Name(name) => name,
                TsOptionValue::Missing => {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("{opt} requires a parameter"),
                    ))
                }
                TsOptionValue::Invalid => {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        format!("argument of {opt} must be a name"),
                    ))
                }
            };
            if opt == "parser" {
                parser = Some(env.resolve_ts_parser(value)?);
            } else {
                copy = Some(
                    env.lookup_ts_config(value)?
                        .ok_or_else(|| missing("configuration", value))?,
                );
            }
        }
        let (parser, mappings) = match (parser, copy) {
            (Some(_), Some(_)) => {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "cannot specify both PARSER and COPY options",
                ))
            }
            (Some(oid), None) => (oid, BTreeMap::new()),
            (None, Some(source)) => (source.parser, source.mappings),
            (None, None) => {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    "text search parser is required",
                ))
            }
        };
        if env.ts_config_in_namespace(ns, &name.name).is_some() {
            return Err(duplicate(
                "pg_ts_config_cfgname_index",
                "pg_ts_config",
                format!("Key (cfgname, cfgnamespace)=({}, {ns}) already exists.", name.name),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::TsConfig(TsConfig {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: self.current_user(),
            parser,
            mappings,
        }))?;
        self.record_created(address(oid));
        Ok(())
    }

    pub fn map_ts_config(&mut self, name: &QName, tokens: &[String], action: &TsMapping) -> Result<()> {
        let env = self.env()?;
        let mut config = env
            .lookup_ts_config(name)?
            .ok_or_else(|| missing("configuration", name))?;
        let addr = address(config.oid);
        self.require_owner(&addr)?;
        let tokens = token_ids(config.parser, tokens)?;
        let mut notices = Vec::new();
        match action {
            TsMapping::Drop { if_exists } => {
                for (token, id) in tokens {
                    if config.mappings.remove(&id).is_none() {
                        let message = format!("mapping for token type \"{token}\" does not exist");
                        if !if_exists {
                            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, message));
                        }
                        notices.push(PgError::notice(format!("{message}, skipping")));
                    }
                }
            }
            TsMapping::Set {
                overwrite,
                dictionaries,
            } => {
                let chain = dictionaries
                    .iter()
                    .map(|d| Ok(env.resolve_ts_dict(d)?.oid))
                    .collect::<Result<Vec<_>>>()?;
                for (_, id) in tokens {
                    if !overwrite && config.mappings.contains_key(&id) {
                        return Err(duplicate(
                            "pg_ts_config_map_index",
                            "pg_ts_config_map",
                            format!(
                                "Key (mapcfg, maptokentype, mapseqno)=({}, {id}, 1) already exists.",
                                config.oid
                            ),
                        ));
                    }
                    config.mappings.insert(id, chain.clone());
                }
            }
            TsMapping::Replace { old, new } => {
                let old = env.resolve_ts_dict(old)?.oid;
                let new = env.resolve_ts_dict(new)?.oid;
                for (token, chain) in &mut config.mappings {
                    if tokens.is_empty() || tokens.iter().any(|(_, id)| id == token) {
                        for dict in chain.iter_mut().filter(|d| **d == old) {
                            *dict = new;
                        }
                    }
                }
            }
        }
        let changed = env
            .ts_config_by_oid(config.oid)
            .is_some_and(|old| old.mappings != config.mappings);
        if changed {
            if addr.is_pinned() {
                return Err(PgError::unimplemented(
                    "CAT-EXT-TS",
                    "altering builtin text search configurations",
                ));
            }
            self.put_ext(ExtObject::TsConfig(config))?;
        }
        for notice in notices {
            self.notice(notice);
        }
        Ok(())
    }

    /// `ALTER TEXT SEARCH CONFIGURATION|DICTIONARY ... RENAME TO | SET SCHEMA | OWNER TO`, then have
    /// `rewriter` print the stored expressions that name the object again.
    // CONTRACT
    pub fn alter_ts_following(
        &mut self,
        stmt: &ExtDdl,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let before = self.env()?;
        let (addr, regtype) = match stmt {
            ExtDdl::AlterTsConfig { name, .. } => {
                let config = before.lookup_ts_config(name)?.ok_or_else(|| missing("configuration", name))?;
                (address(config.oid), "regconfig")
            }
            ExtDdl::AlterTsDictionary { name, .. } => {
                let dict = before.lookup_ts_dict(name)?.ok_or_else(|| missing("dictionary", name))?;
                (ObjectAddress::new(ObjClass::TsDictionary, dict.oid), "regdictionary")
            }
            _ => return self.run_ext(stmt),
        };
        let identity = |env: &CatalogEnv| match addr.class {
            ObjClass::TsConfig => env.ts_config_by_oid(addr.oid).map(|c| (c.namespace, c.name)),
            _ => env.ts_dict_by_oid(addr.oid).map(|d| (d.namespace, d.name)),
        };
        let old = identity(&before);
        self.run_ext(stmt)?;
        let new = identity(&self.env()?);
        let (Some((old_ns, old_name)), Some((new_ns, new_name))) = (old, new) else { return Ok(()) };
        if old_ns == new_ns && old_name == new_name {
            return Ok(());
        }
        let change = NameChange::RegObject {
            regtype,
            old_schema: self.schema_name(old_ns)?,
            old: old_name.clone(),
            new_schema: self.schema_name(new_ns)?,
            new: new_name,
        };
        self.rewrite_dependents(&[addr], &change, rewriter)?;
        self.rewrite_statement_texts(&before, &old_name, rewriter)
    }

    pub fn alter_ts_config(&mut self, name: &QName, action: &AlterExt) -> Result<()> {
        let env = self.env()?;
        let config = env
            .lookup_ts_config(name)?
            .ok_or_else(|| missing("configuration", name))?;
        let addr = address(config.oid);
        self.require_owner(&addr)?;
        if addr.is_pinned() {
            return Err(PgError::unimplemented(
                "CAT-EXT-TS",
                "altering builtin text search configurations",
            ));
        }
        self.alter_ext_generic(&addr, action)
    }

    pub fn create_ts_dict(&mut self, name: &QName, defs: &[(String, Option<TsArg>)]) -> Result<()> {
        let env = self.env()?;
        let ns = match &name.schema {
            Some(schema) => env.explicit_namespace_oid(schema)?,
            None => env.creation_namespace()?,
        };
        self.require_schema_create(ns)?;
        let mut template = None;
        let mut rest = Vec::new();
        for (option, value) in defs {
            if option != "template" {
                rest.push((option.clone(), value.clone()));
                continue;
            }
            let value = match value {
                Some(TsArg::Name(n)) => n.clone(),
                Some(TsArg::Text(s)) => QName::new(None, s.clone()),
                Some(TsArg::Number(n)) => QName::new(None, n.clone()),
                None => return Err(PgError::new(SqlState::SYNTAX_ERROR, "template requires a parameter")),
            };
            template = Some(env.resolve_ts_template(&value)?);
        }
        let template = template.ok_or_else(|| {
            PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "text search template is required")
        })?;
        let options = options_of(&rest);
        env.build_ts_dictionary(template, &options)?;
        let options = serialize(&options)?;
        if env.ts_dict_in_namespace(ns, &name.name).is_some() {
            return Err(duplicate(
                "pg_ts_dict_dictname_index",
                "pg_ts_dict",
                format!("Key (dictname, dictnamespace)=({}, {ns}) already exists.", name.name),
            ));
        }
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::TsDict(TsDict {
            oid,
            name: name.name.clone(),
            namespace: ns,
            owner: self.current_user(),
            template,
            options,
        }))?;
        self.record_created(ObjectAddress::new(ObjClass::TsDictionary, oid));
        Ok(())
    }

    /// The dictionary an ALTER names, which the current user must own.
    fn owned_ts_dict(&mut self, name: &QName) -> Result<TsDict> {
        let dict = self.env()?.resolve_ts_dict(name)?;
        let addr = ObjectAddress::new(ObjClass::TsDictionary, dict.oid);
        self.require_owner(&addr)?;
        if addr.is_pinned() {
            return Err(PgError::unimplemented("CAT-EXT-TS", "altering builtin text search dictionaries"));
        }
        Ok(dict)
    }

    pub fn alter_ts_dict_options(&mut self, name: &QName, defs: &[(String, Option<TsArg>)]) -> Result<()> {
        let mut dict = self.owned_ts_dict(name)?;
        let mut options = match &dict.options {
            Some(text) => tslex::deserialize_options(text)?,
            None => Vec::new(),
        };
        for option in options_of(defs) {
            options.retain(|old| old.name != option.name);
            if option.value.is_some() {
                options.push(option);
            }
        }
        self.env()?.build_ts_dictionary(dict.template, &options)?;
        dict.options = serialize(&options)?;
        self.put_ext(ExtObject::TsDict(dict))
    }

    pub fn alter_ts_dict(&mut self, name: &QName, action: &AlterExt) -> Result<()> {
        let dict = self.owned_ts_dict(name)?;
        self.alter_ext_generic(&ObjectAddress::new(ObjClass::TsDictionary, dict.oid), action)
    }

    pub fn drop_ts_dicts(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        for name in names {
            let dict = match env.lookup_ts_dict(name) {
                Ok(dict) => dict,
                Err(error) if if_exists && error.sqlstate == SqlState::INVALID_SCHEMA_NAME => {
                    self.notice(PgError::notice(format!("{}, skipping", error.message)));
                    continue;
                }
                Err(error) => return Err(error),
            };
            match dict {
                Some(dict) => {
                    let addr = ObjectAddress::new(ObjClass::TsDictionary, dict.oid);
                    let schema_owner = self.owner_of(&ObjectAddress::namespace(dict.namespace))?;
                    if !graph.has_privs_of_role(self.current_user(), schema_owner)? {
                        self.require_owner(&addr)?;
                    }
                    targets.push(addr);
                }
                None if if_exists => {
                    let error = missing("dictionary", name);
                    self.notice(PgError::notice(format!("{}, skipping", error.message)));
                }
                None => return Err(missing("dictionary", name)),
            }
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    pub fn drop_ts_configs(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        for name in names {
            let config = match env.lookup_ts_config(name) {
                Ok(config) => config,
                Err(error) if if_exists && error.sqlstate == SqlState::INVALID_SCHEMA_NAME => {
                    self.notice(PgError::notice(format!("{}, skipping", error.message)));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(config) = config {
                let addr = address(config.oid);
                let schema_owner = self.owner_of(&ObjectAddress::namespace(config.namespace))?;
                if !graph.has_privs_of_role(self.current_user(), schema_owner)? {
                    self.require_owner(&addr)?;
                }
                if addr.is_pinned() {
                    return Err(PgError::unimplemented(
                        "CAT-EXT-TS",
                        "dropping builtin text search configurations",
                    ));
                }
                targets.push(addr);
            } else if if_exists {
                let error = missing("configuration", name);
                self.notice(PgError::notice(format!("{}, skipping", error.message)));
            } else {
                return Err(missing("configuration", name));
            }
        }
        self.drop_objects(
            &targets,
            if cascade {
                DropBehavior::Cascade
            } else {
                DropBehavior::Restrict
            },
        )
    }
}
