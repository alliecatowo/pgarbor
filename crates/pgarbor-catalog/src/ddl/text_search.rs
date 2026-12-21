//! Transactional text-search configuration DDL. The parser and dictionary OIDs are metadata;
//! tokenization and lexization are separate runtime capabilities.
use std::collections::BTreeMap;

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::acl::RoleGraph;
use crate::builtin::{BOOTSTRAP_SUPERUSER, PG_CATALOG_NAMESPACE};
use crate::ddl::ext_spec::{AlterExt, QName, TsMapping, TsOptionValue};
use crate::env::CatalogEnv;
use crate::model::ext::TsConfig;
use crate::model::{DropBehavior, ExtObject, ObjClass, ObjectAddress};
use crate::txn::CatalogTxn;

const DEFAULT_PARSER: Oid = 3722;
const SIMPLE_DICTIONARY: Oid = 3765;
const SIMPLE_CONFIG: Oid = 3748;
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

// wparser_def.c: tok_alias is indexed by token ID, with slot 0 unused.
const TOKEN_ALIASES: &[&str] = &[
    "",
    "asciiword",
    "word",
    "numword",
    "email",
    "url",
    "host",
    "sfloat",
    "version",
    "hword_numpart",
    "hword_part",
    "hword_asciipart",
    "blank",
    "tag",
    "protocol",
    "numhword",
    "asciihword",
    "hword",
    "url_path",
    "file",
    "float",
    "int",
    "uint",
    "entity",
];

fn snowball_languages() -> impl Iterator<Item = (Oid, &'static str)> {
    LANGUAGES
        .iter()
        .copied()
        .enumerate()
        .map(|(i, name)| (FIRST_SNOWBALL_DICT + 2 * i as Oid, name))
}

pub(crate) fn builtin_dictionaries() -> impl Iterator<Item = (Oid, String, Oid, Option<String>)> {
    std::iter::once((SIMPLE_DICTIONARY, "simple".into(), 3727, None)).chain(snowball_languages().map(|(oid, name)| {
        let mut options = format!("language = '{name}'");
        if STOPWORDS.contains(&name) {
            options.push_str(&format!(", stopwords = '{name}'"));
        }
        (oid, format!("{name}_stem"), 13234, Some(options))
    }))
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

    /// Qualified name or first match on the non-relation search path.
    pub fn lookup_ts_config(&self, name: &QName) -> Result<Option<TsConfig>> {
        if let Some(schema) = &name.schema {
            let ns = self.namespace_oid(schema)?;
            self.check_ts_schema_usage(ns)?;
            return Ok(self.ts_config_in_namespace(ns, &name.name));
        }
        for ns in &self.path().effective {
            if self.has_ts_schema_usage(*ns)? {
                if let Some(config) = self.ts_config_in_namespace(*ns, &name.name) {
                    return Ok(Some(config));
                }
            }
        }
        Ok(None)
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
            let ns = self.namespace_oid(schema)?;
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

    fn resolve_ts_dictionary(&self, name: &QName) -> Result<Oid> {
        if self.ts_builtin_namespace(name)? {
            if let Some((oid, _, _, _)) = builtin_dictionaries().find(|(_, n, _, _)| *n == name.name) {
                return Ok(oid);
            }
        }
        Err(missing("dictionary", name))
    }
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
            let id = TOKEN_ALIASES
                .iter()
                .skip(1)
                .position(|alias| *alias == name)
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
            Some(schema) => env.namespace_oid(schema)?,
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
                    .map(|d| env.resolve_ts_dictionary(d))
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
                let old = env.resolve_ts_dictionary(old)?;
                let new = env.resolve_ts_dictionary(new)?;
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
