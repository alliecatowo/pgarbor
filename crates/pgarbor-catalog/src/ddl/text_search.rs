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
        let ext = &self.snapshot().data().ext;
        builtin_configs()
            .filter(|c| !matches!(ext.get(&c.oid), Some(ExtObject::TsConfig(_))))
            .chain(self.user_ts_configs().cloned())
    }

    pub fn ts_config_by_oid(&self, oid: Oid) -> Option<TsConfig> {
        if let Some(ExtObject::TsConfig(c)) = self.snapshot().data().ext.get(&oid) {
            return Some(c.clone());
        }
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_configs().find(|c| c.oid == oid);
        }
        None
    }

    pub(crate) fn ts_config_in_namespace(&self, ns: Oid, name: &str) -> Option<TsConfig> {
        self.ts_configs().find(|c| c.namespace == ns && c.name == name)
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
        let ext = &self.snapshot().data().ext;
        builtin_dictionaries()
            .filter(|d| !matches!(ext.get(&d.oid), Some(ExtObject::TsDict(_))))
            .chain(ext.values().filter_map(|obj| match obj {
                ExtObject::TsDict(d) => Some(d.clone()),
                _ => None,
            }))
    }

    pub fn ts_dict_by_oid(&self, oid: Oid) -> Option<TsDict> {
        if let Some(ExtObject::TsDict(d)) = self.snapshot().data().ext.get(&oid) {
            return Some(d.clone());
        }
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_dictionaries().find(|d| d.oid == oid);
        }
        None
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
        let mut visited = Vec::new();
        self.build_ts_dictionary_rec(&dict, &mut visited)
    }

    fn ts_template_for_options(&self, template: Oid, options: &[DictOption]) -> Result<Template> {
        let kind = self.ts_template_kind(template)?;
        if !options.is_empty()
            && let Some(row) = self.ts_template_by_oid(template).filter(|t| t.init == 0) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("text search template \"{}\" does not accept options", row.name),
                ));
            }
        Ok(kind)
    }

    /// Run a template's init function. Initialized dictionaries depend only on their options
    /// (and the embedded files), so they are shared; a thesaurus also depends on what its
    /// subdictionary's name resolves to and is built each time.
    fn build_ts_dictionary(&self, template: Oid, options: &[DictOption]) -> Result<Arc<Dictionary>> {
        let mut visited = Vec::new();
        self.build_ts_dictionary_cached(template, options, &mut visited)
    }

    /// Recursively build a `pg_ts_dict` row while guarding against thesaurus cycles and
    /// excessive nesting depth (`54001 stack depth limit exceeded`).
    fn build_ts_dictionary_rec(&self, dict: &TsDict, visited: &mut Vec<Oid>) -> Result<Arc<Dictionary>> {
        if visited.contains(&dict.oid) || visited.len() >= 64 {
            return Err(PgError::new(SqlState(*b"54001"), "stack depth limit exceeded"));
        }
        let options = match &dict.options {
            Some(text) => tslex::deserialize_options(text)?,
            None => Vec::new(),
        };
        visited.push(dict.oid);
        let res = self.build_ts_dictionary_cached(dict.template, &options, visited);
        visited.pop();
        res
    }

    fn build_ts_dictionary_cached(
        &self,
        template: Oid,
        options: &[DictOption],
        visited: &mut Vec<Oid>,
    ) -> Result<Arc<Dictionary>> {
        static CACHE: Mutex<Option<HashMap<String, Arc<Dictionary>>>> = Mutex::new(None);
        const MAX_CACHED: usize = 256;
        let kind = self.ts_template_for_options(template, options)?;
        let key = format!("{kind:?} {options:?}");
        if kind != Template::Thesaurus
            && let Some(found) = CACHE.lock().ok().and_then(|cache| cache.as_ref()?.get(&key).cloned()) {
                return Ok(found);
            }
        let built = Arc::new(self.build_ts_dictionary_raw(kind, options, visited)?);
        if kind != Template::Thesaurus
            && let Ok(mut cache) = CACHE.lock() {
                let cache = cache.get_or_insert_with(HashMap::new);
                if cache.len() < MAX_CACHED {
                    cache.insert(key, built.clone());
                }
            }
        Ok(built)
    }

    fn build_ts_dictionary_raw(
        &self,
        kind: Template,
        options: &[DictOption],
        visited: &mut Vec<Oid>,
    ) -> Result<Dictionary> {
        let ctype = TypeEnv::database_text(self).ctype;
        let visited = std::cell::RefCell::new(visited);
        Dictionary::build(ctype, kind, options, &|name| {
            let dict = self.resolve_ts_dict(&self.qualified_name(name)?)?;
            let mut visited = visited.borrow_mut();
            if visited.contains(&dict.oid) || visited.len() >= 64 {
                return Err(PgError::new(SqlState(*b"54001"), "stack depth limit exceeded"));
            }
            let options = match &dict.options {
                Some(text) => tslex::deserialize_options(text)?,
                None => Vec::new(),
            };
            let kind = self.ts_template_for_options(dict.template, &options)?;
            visited.push(dict.oid);
            let res = self.build_ts_dictionary_raw(kind, &options, &mut visited);
            visited.pop();
            res
        })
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
        let ext = &self.snapshot().data().ext;
        let (oid, name, [start, token, end, headline, lextype]) = DEFAULT_PARSER_ROW;
        let namespace = PG_CATALOG_NAMESPACE;
        let builtin = TsParser { oid, name: name.into(), namespace, start, token, end, lextype, headline };
        std::iter::once(builtin)
            .filter(|p| !matches!(ext.get(&p.oid), Some(ExtObject::TsParser(_))))
            .chain(ext.values().filter_map(|obj| match obj {
                ExtObject::TsParser(p) => Some(p.clone()),
                _ => None,
            }))
    }

    pub fn ts_parser_by_oid(&self, oid: Oid) -> Option<TsParser> {
        if let Some(ExtObject::TsParser(p)) = self.snapshot().data().ext.get(&oid) {
            return Some(p.clone());
        }
        let (b_oid, name, [start, token, end, headline, lextype]) = DEFAULT_PARSER_ROW;
        (oid == b_oid).then(|| TsParser {
            oid,
            name: name.into(),
            namespace: PG_CATALOG_NAMESPACE,
            start,
            token,
            end,
            lextype,
            headline,
        })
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
        let ext = &self.snapshot().data().ext;
        let builtin = TEMPLATES.iter().map(|&(oid, name, _, init, lexize)| TsTemplate {
            oid,
            name: name.into(),
            namespace: PG_CATALOG_NAMESPACE,
            init,
            lexize,
        });
        builtin
            .filter(|t| !matches!(ext.get(&t.oid), Some(ExtObject::TsTemplate(_))))
            .chain(ext.values().filter_map(|obj| match obj {
                ExtObject::TsTemplate(t) => Some(t.clone()),
                _ => None,
            }))
    }

    pub fn ts_template_by_oid(&self, oid: Oid) -> Option<TsTemplate> {
        if let Some(ExtObject::TsTemplate(t)) = self.snapshot().data().ext.get(&oid) {
            return Some(t.clone());
        }
        TEMPLATES.iter().find(|t| t.0 == oid).map(|&(oid, name, _, init, lexize)| TsTemplate {
            oid,
            name: name.into(),
            namespace: PG_CATALOG_NAMESPACE,
            init,
            lexize,
        })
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

#[path = "text_search_ddl.rs"]
mod text_search_ddl;
