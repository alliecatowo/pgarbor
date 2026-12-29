//! Text-search dictionaries and configurations: the pinned builtin objects, name lookup,
//! transactional DDL, and the runtime dictionaries `pgarbor_types::tslex` builds from them.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::tslex::{self, Analyzer, DictOption, Dictionary, OptionValue, Template};

use crate::builtin::{BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};
use crate::ddl::ext_spec::{AlterExt, ExtDdl, QName, TsArg, TsMapping, TsOptionValue};
use crate::ddl::spec::{ExprRewriter, NameChange};
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::ext::{TsConfig, TsDict, TsParser, TsTemplate};
use crate::model::{DropBehavior, ExtObject, ObjClass, ObjectAddress};
use crate::ownership::Written;
use crate::stored_names::NameUse;
use crate::txn::CatalogTxn;
use super::ext_operator::{func_signature, lookup_func_exact};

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
    /// `identity` gives the namespace and name of a recorded dependency. Stored text records every
    /// such reference, built-in ones too; only older definitions miss and use the session's path.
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

    /// Qualified name or first match on the non-relation search path.
    pub fn lookup_ts_config(&self, name: &QName) -> Result<Option<TsConfig>> {
        if let Some(schema) = &name.schema {
            let ns = self.namespace_for_use(schema)?;
            return Ok(self.ts_config_in_namespace(ns, &name.name));
        }
        let recorded = self.stored_ts_object(ObjClass::TsConfig, &name.name, NameUse::TsConfig, |oid| {
            self.ts_config_by_oid(oid).map(|c| (c.namespace, c.name))
        })?;
        if let Some(oid) = recorded {
            return Ok(self.ts_config_by_oid(oid));
        }
        for ns in &self.session_path().effective {
            if let Some(config) = self.ts_config_in_namespace(*ns, &name.name) {
                return Ok(Some(config));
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
            let ns = self.namespace_for_use(schema)?;
            return Ok(self.ts_dict_in_namespace(ns, &name.name));
        }
        let recorded = self.stored_ts_object(ObjClass::TsDictionary, &name.name, NameUse::TsDict, |oid| {
            self.ts_dict_by_oid(oid).map(|d| (d.namespace, d.name))
        })?;
        if let Some(oid) = recorded {
            return Ok(self.ts_dict_by_oid(oid));
        }
        for ns in &self.session_path().effective {
            if let Some(dict) = self.ts_dict_in_namespace(*ns, &name.name) {
                return Ok(Some(dict));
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
        let kind = self.ts_template_kind(template)?;
        if !options.is_empty() {
            if let Some(row) = self.ts_template_by_oid(template).filter(|t| t.init == 0) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("text search template \"{}\" does not accept options", row.name),
                ));
            }
        }
        let key = format!("{kind:?} {options:?}");
        let ctype = TypeEnv::database_text(self).ctype;
        if let Some(found) = CACHE.lock().ok().and_then(|cache| cache.as_ref()?.get(&key).cloned()) {
            return Ok(found);
        }
        let built = Arc::new(Dictionary::build(ctype, kind, options, &|name| {
            let dict = self.resolve_ts_dict(&self.qualified_name(name)?)?;
            let kind = self.ts_template_kind(dict.template)?;
            if kind == Template::Thesaurus {
                return Err(PgError::unimplemented("CAT-EXT-TS", "a thesaurus as subdictionary of a thesaurus"));
            }
            let options = match &dict.options {
                Some(text) => tslex::deserialize_options(text)?,
                None => Vec::new(),
            };
            Dictionary::build(ctype, kind, &options, &|_| Err(PgError::internal("unexpected subdictionary")))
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
        if !self.runs_default_parser(config.parser) {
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

    /// The built-in parser and the transaction-visible ones.
    pub fn ts_parsers(&self) -> impl Iterator<Item = TsParser> + '_ {
        let (oid, name, [start, token, end, headline, lextype]) = DEFAULT_PARSER_ROW;
        let namespace = PG_CATALOG_NAMESPACE;
        let builtin = TsParser { oid, name: name.into(), namespace, start, token, end, lextype, headline };
        std::iter::once(builtin).chain(self.snapshot().data().ext.values().filter_map(|obj| match obj {
            ExtObject::TsParser(p) => Some(p.clone()),
            _ => None,
        }))
    }

    pub fn ts_parser_by_oid(&self, oid: Oid) -> Option<TsParser> {
        self.ts_parsers().find(|p| p.oid == oid)
    }

    pub(crate) fn ts_parser_in_namespace(&self, ns: Oid, name: &str) -> Option<TsParser> {
        self.ts_parsers().find(|p| p.namespace == ns && p.name == name)
    }

    pub fn lookup_ts_parser(&self, name: &QName) -> Result<Option<TsParser>> {
        if let Some(schema) = &name.schema {
            let ns = self.namespace_for_use(schema)?;
            return Ok(self.ts_parser_in_namespace(ns, &name.name));
        }
        let mut path = self.session_path().effective.iter();
        Ok(path.find_map(|ns| self.ts_parser_in_namespace(*ns, &name.name)))
    }

    pub fn ts_parser_is_visible(&self, oid: Oid) -> Result<bool> {
        let Some(parser) = self.ts_parser_by_oid(oid) else { return Ok(false) };
        let first = self.lookup_ts_parser(&QName::new(None, parser.name))?;
        Ok(first.is_some_and(|found| found.oid == oid))
    }

    /// The built-in templates and the transaction-visible ones.
    pub fn ts_templates(&self) -> impl Iterator<Item = TsTemplate> + '_ {
        let builtin = TEMPLATES.iter().map(|&(oid, name, _, init, lexize)| TsTemplate {
            oid,
            name: name.into(),
            namespace: PG_CATALOG_NAMESPACE,
            init,
            lexize,
        });
        builtin.chain(self.snapshot().data().ext.values().filter_map(|obj| match obj {
            ExtObject::TsTemplate(t) => Some(t.clone()),
            _ => None,
        }))
    }

    pub fn ts_template_by_oid(&self, oid: Oid) -> Option<TsTemplate> {
        self.ts_templates().find(|t| t.oid == oid)
    }

    pub(crate) fn ts_template_in_namespace(&self, ns: Oid, name: &str) -> Option<TsTemplate> {
        self.ts_templates().find(|t| t.namespace == ns && t.name == name)
    }

    pub fn lookup_ts_template(&self, name: &QName) -> Result<Option<TsTemplate>> {
        if let Some(schema) = &name.schema {
            let ns = self.namespace_for_use(schema)?;
            return Ok(self.ts_template_in_namespace(ns, &name.name));
        }
        let mut path = self.session_path().effective.iter();
        Ok(path.find_map(|ns| self.ts_template_in_namespace(*ns, &name.name)))
    }

    pub fn ts_template_is_visible(&self, oid: Oid) -> Result<bool> {
        let Some(template) = self.ts_template_by_oid(oid) else { return Ok(false) };
        let first = self.lookup_ts_template(&QName::new(None, template.name))?;
        Ok(first.is_some_and(|found| found.oid == oid))
    }

    /// What a template does, which its `lexize` function decides.
    fn ts_template_kind(&self, oid: Oid) -> Result<Template> {
        let template = self.ts_template_by_oid(oid).ok_or_else(|| {
            PgError::new(SqlState::INTERNAL_ERROR, format!("cache lookup failed for text search template {oid}"))
        })?;
        self.ts_lexize_template(template.lexize)
            .map(|(kind, _)| kind)
            .ok_or_else(|| PgError::internal("unknown text search lexize function"))
    }

    /// The template that `lexize` implements and the `init` function it goes with: a built-in one, or
    /// one of an extension.
    fn ts_lexize_template(&self, lexize: Oid) -> Option<(Template, Oid)> {
        if let Some(found) = TEMPLATES.iter().find(|t| t.4 == lexize) {
            return Some((found.2, found.3));
        }
        let function = self.snapshot().function(lexize).filter(|f| f.language == crate::builtin::LANG_C)?;
        let kind = Template::of_extension_symbol(&function.body)?;
        let init = self.snapshot().data().functions.values().find(|f| {
            f.language == crate::builtin::LANG_C && f.namespace == function.namespace && Some(f.body.as_str()) == kind.extension_init()
        });
        Some((kind, init.map_or(0, |f| f.oid)))
    }

    /// Whether the parser is one this engine runs: the built-in word parser, under any name.
    fn runs_default_parser(&self, parser: Oid) -> bool {
        parser == DEFAULT_PARSER || self.ts_parser_by_oid(parser).is_some()
    }

    fn resolve_ts_parser(&self, name: &QName) -> Result<Oid> {
        self.lookup_ts_parser(name)?.map(|p| p.oid).ok_or_else(|| missing("parser", name))
    }

    /// Check a `default_text_search_config` value and return its schema-qualified form.
    pub fn ts_config_setting(&self, value: &str) -> Result<String> {
        let found = self.qualified_name(value).and_then(|name| self.lookup_ts_config(&name));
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
        self.resolve_ts_parser(&self.qualified_name(name)?).map(|_| ())
    }

    fn resolve_ts_template(&self, name: &QName) -> Result<Oid> {
        self.lookup_ts_template(name)?.map(|t| t.oid).ok_or_else(|| missing("template", name))
    }

    /// A dotted name written as a definition value (`stringToQualifiedNameList`).
    fn qualified_name(&self, text: &str) -> Result<QName> {
        let mut parts = crate::typeenv::split_qualified(text, pgarbor_types::text::encoding::UTF8).ok_or_else(|| PgError::new(SqlState::INVALID_NAME, "invalid name syntax"))?;
        let name = parts.pop().ok_or_else(|| PgError::new(SqlState::INVALID_NAME, "invalid name syntax"))?;
        match parts.as_slice() {
            [] => Ok(QName::new(None, name)),
            [schema] => Ok(QName::new(Some(schema.clone()), name)),
            [db, schema] if self.snapshot().database(self.database()).is_some_and(|d| d.name == *db) => Ok(QName::new(Some(schema.clone()), name)),
            [_, _] => Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cross-database references are not implemented: {text}"))),
            _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("improper qualified name (too many dotted names): {text}"))),
        }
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

fn token_ids(parser: Oid, tokens: &[String]) -> Result<Vec<(&str, i32)>> {
    if parser != DEFAULT_PARSER && parser < pgarbor_common::FIRST_NORMAL_OID {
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
            return Err(errors::catalog_key_exists(
                "pg_ts_config",
                "pg_ts_config_cfgname_index",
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
                        return Err(errors::catalog_key_exists(
                            "pg_ts_config_map",
                            "pg_ts_config_map_index",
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
            return Err(errors::catalog_key_exists(
                "pg_ts_dict",
                "pg_ts_dict_dictname_index",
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

    /// `DROP TEXT SEARCH PARSER | TEMPLATE`. Both belong to the superusers.
    pub fn drop_ts_parsers(&mut self, template: bool, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let kind = if template { "template" } else { "parser" };
        let class = if template { ObjClass::TsTemplate } else { ObjClass::TsParser };
        let env = self.env()?;
        let user = self.current_user();
        let mut targets = Vec::new();
        for name in names {
            if let Some(schema) = &name.schema {
                if if_exists && env.explicit_namespace(schema).is_none() {
                    self.notice(crate::errors::schema_does_not_exist_skipping(schema));
                    continue;
                }
            }
            let found = if template {
                env.lookup_ts_template(name)?.map(|t| t.oid)
            } else {
                env.lookup_ts_parser(name)?.map(|p| p.oid)
            };
            let Some(oid) = found else {
                if !if_exists {
                    return Err(missing(kind, name));
                }
                let message = format!("text search {kind} \"{}\" does not exist, skipping", name.display());
                self.notice(PgError::notice(message));
                continue;
            };
            if !self.is_superuser(user)? {
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser"));
            }
            if oid < pgarbor_common::FIRST_NORMAL_OID {
                return Err(PgError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot drop text search {kind} {} because it is required by the database system", name.name),
                ));
            }
            targets.push(ObjectAddress::new(class, oid));
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// The function a definition element of a parser or template names, which must take `args` and
    /// return `result`.
    fn ts_support_function(&mut self, value: Option<&TsArg>, option: &str, args: &[Oid], result: Oid) -> Result<Oid> {
        let name = match value {
            Some(TsArg::Name(n)) => n.clone(),
            Some(TsArg::Text(s)) => QName::new(None, s.clone()),
            Some(TsArg::Number(n)) => QName::new(None, n.clone()),
            None => return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{option} requires a parameter"))),
        };
        let env = self.env()?;
        let oid = lookup_func_exact(&env, &name, args, false)?
            .ok_or_else(|| PgError::internal("support function lookup"))?;
        let candidates = env.function_candidates(name.schema.as_deref(), &name.name)?;
        if !candidates.iter().any(|c| c.oid == oid && c.ret == result) {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!(
                    "function {} should return type {}",
                    func_signature(&env, &name, args),
                    pgarbor_types::names::display_name(&env, result)
                ),
            ));
        }
        Ok(oid)
    }

    pub fn create_ts_support(&mut self, template: bool, name: &QName, defs: &[(String, Option<TsArg>)]) -> Result<()> {
        const INTERNAL: Oid = 2281;
        const INT4: Oid = 23;
        const VOID: Oid = 2278;
        const TSQUERY: Oid = 3615;
        let kind = if template { "template" } else { "parser" };
        let user = self.current_user();
        if !self.is_superuser(user)? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("must be superuser to create text search {kind}s"),
            ));
        }
        let env = self.env()?;
        let ns = match &name.schema {
            Some(schema) => env.explicit_namespace_oid(schema)?,
            None => env.creation_namespace()?,
        };
        // Parameter name, argument types and result type, in the order PG requires them.
        let params: &[(&str, &[Oid], Oid)] = if template {
            &[("init", &[INTERNAL], INTERNAL), ("lexize", &[INTERNAL; 4], INTERNAL)]
        } else {
            &[
                ("start", &[INTERNAL, INT4], INTERNAL),
                ("gettoken", &[INTERNAL; 3], INTERNAL),
                ("end", &[INTERNAL], VOID),
                ("headline", &[INTERNAL, INTERNAL, TSQUERY], INTERNAL),
                ("lextypes", &[INTERNAL], INTERNAL),
            ]
        };
        let mut functions = vec![0; params.len()];
        for (option, value) in defs {
            let Some(at) = params.iter().position(|p| p.0 == option) else {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("text search {kind} parameter \"{option}\" not recognized"),
                ));
            };
            let (_, args, result) = params[at];
            functions[at] = self.ts_support_function(value.as_ref(), option, args, result)?;
        }
        for (param, function) in params.iter().zip(&functions) {
            if *function == 0 && !matches!(param.0, "init" | "headline") {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("text search {kind} {} method is required", param.0),
                ));
            }
        }
        let taken = if template {
            env.ts_template_in_namespace(ns, &name.name).is_some()
        } else {
            env.ts_parser_in_namespace(ns, &name.name).is_some()
        };
        if taken {
            let (index, table, column) = if template {
                ("pg_ts_template_tmplname_index", "pg_ts_template", "tmpl")
            } else {
                ("pg_ts_parser_prsname_index", "pg_ts_parser", "prs")
            };
            let detail = format!("Key ({column}name, {column}namespace)=({}, {ns}) already exists.", name.name);
            return Err(errors::catalog_key_exists(table, index, detail));
        }
        // Only the functions of the built-in parser and dictionaries can be run.
        let oid = match functions[..] {
            [init, lexize] => {
                let known = env.ts_lexize_template(lexize);
                if !known.is_some_and(|(_, its)| init == 0 || init == its) {
                    return Err(PgError::unimplemented("CAT-EXT-TS", "text search templates with other functions"));
                }
                let oid = self.new_oid()?;
                let name = name.name.clone();
                self.put_ext(ExtObject::TsTemplate(TsTemplate { oid, name, namespace: ns, init, lexize }))?;
                oid
            }
            [start, token, end, headline, lextype] => {
                let (_, _, [s, t, e, h, l]) = DEFAULT_PARSER_ROW;
                if (start, token, end, lextype) != (s, t, e, l) || !(headline == 0 || headline == h) {
                    return Err(PgError::unimplemented("CAT-EXT-TS", "text search parsers with other functions"));
                }
                let oid = self.new_oid()?;
                let name = name.name.clone();
                let parser = TsParser { oid, name, namespace: ns, start, token, end, lextype, headline };
                self.put_ext(ExtObject::TsParser(parser))?;
                oid
            }
            _ => return Err(PgError::internal("text search function list")),
        };
        let class = if template { ObjClass::TsTemplate } else { ObjClass::TsParser };
        self.record_created(ObjectAddress::new(class, oid));
        Ok(())
    }

    pub fn alter_ts_support(&mut self, template: bool, name: &QName, action: &AlterExt) -> Result<()> {
        let env = self.env()?;
        let (kind, class, found) = if template {
            ("template", ObjClass::TsTemplate, env.lookup_ts_template(name)?.map(|t| t.oid))
        } else {
            ("parser", ObjClass::TsParser, env.lookup_ts_parser(name)?.map(|p| p.oid))
        };
        let addr = ObjectAddress::new(class, found.ok_or_else(|| missing(kind, name))?);
        if addr.is_pinned() {
            return Err(PgError::unimplemented("CAT-EXT-TS", "altering builtin text search parsers and templates"));
        }
        self.alter_ext_generic(&addr, action)
    }

    pub fn drop_ts_dicts(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for name in names {
            let dict = match env.lookup_ts_dict(name) {
                Ok(dict) => dict,
                Err(error) if if_exists && error.sqlstate == SqlState::INVALID_SCHEMA_NAME => { self.notice(PgError::notice(format!("{}, skipping", error.message))); continue; }
                Err(error) => return Err(error),
            };
            match dict {
                Some(dict) => {
                    let addr = ObjectAddress::new(ObjClass::TsDictionary, dict.oid);
                    self.require_drop(&addr, Written::as_named(&name.display()))?;
                    targets.push(addr);
                }
                None if if_exists => { self.notice(PgError::notice(format!("{}, skipping", missing("dictionary", name).message))); }
                None => return Err(missing("dictionary", name)),
            }
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    pub fn drop_ts_configs(&mut self, names: &[QName], if_exists: bool, cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for name in names {
            let config = match env.lookup_ts_config(name) {
                Ok(config) => config,
                Err(error) if if_exists && error.sqlstate == SqlState::INVALID_SCHEMA_NAME => { self.notice(PgError::notice(format!("{}, skipping", error.message))); continue; }
                Err(error) => return Err(error),
            };
            if let Some(config) = config {
                let addr = address(config.oid);
                self.require_drop(&addr, Written::as_named(&name.display()))?;
                targets.push(addr);
            } else if if_exists { self.notice(PgError::notice(format!("{}, skipping", missing("configuration", name).message))); } else { return Err(missing("configuration", name)); }
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ts_qualified_name_and_drop_pinned_config() -> Result<()> {
        let (mut kv, env) = crate::testing::bootstrapped()?;
        assert_eq!(env.qualified_name("postgres.pg_catalog.english")?, QName::new(Some("pg_catalog".into()), "english"));
        let e1 = env.qualified_name("otherdb.pg_catalog.english").unwrap_err();
        assert_eq!((e1.sqlstate, e1.message.as_str()), (SqlState::FEATURE_NOT_SUPPORTED, "cross-database references are not implemented: otherdb.pg_catalog.english"));
        let e_many = env.qualified_name("a.b.c.d").unwrap_err();
        assert_eq!((e_many.sqlstate, e_many.message.as_str()), (SqlState::SYNTAX_ERROR, "improper qualified name (too many dotted names): a.b.c.d"));
        crate::testing::run(&mut kv, &env, |t| {
            let e2 = t.drop_ts_configs(&[QName::new(Some("pg_catalog".into()), "english")], false, false).unwrap_err();
            assert_eq!((e2.sqlstate, e2.message.as_str()), (SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop text search configuration english because it is required by the database system"));
            Ok(())
        })?;
        // When a user schema shadows `english`, dropping `pg_catalog.english` must qualify the name.
        let path = crate::search_path::SearchPath::parse("public, pg_catalog")?;
        let shadowed = CatalogEnv::new(env.snapshot().clone(), &path, env.current_user())?;
        let (_, shadowed) = crate::testing::run(&mut kv, &shadowed, |t| {
            t.create_ts_config(&QName::new(Some("public".into()), "english"), &[("copy".into(), TsOptionValue::Name(QName::new(Some("pg_catalog".into()), "english")))])
        })?;
        crate::testing::run(&mut kv, &shadowed, |t| {
            let e3 = t.drop_ts_configs(&[QName::new(Some("pg_catalog".into()), "english")], false, false).unwrap_err();
            assert_eq!((e3.sqlstate, e3.message.as_str()), (SqlState::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop text search configuration pg_catalog.english because it is required by the database system"));
            Ok(())
        }).map(|_| ())
    }
}
