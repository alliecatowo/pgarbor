//! Lookups of extensibility objects (amendment pgarbor-catalog-09): operators, aggregate
//! definitions, operator families / classes, casts, conversions, collations, extensions, access
//! methods and encodings. Builtin rows come from `pgarbor_types::catalog_data` and `crate::builtin`;
//! user rows from `CatalogData::ext` (`ExtObject`).
//!
//! PG references: `catalog/namespace.c` (`OpernameGetOprid`, `OpernameGetCandidates`,
//! `OperatorIsVisible`, `OpclassnameGetOpcid`, `OpfamilynameGetOpfid`, `CollationGetCollid`,
//! `ConversionGetConid`), `parser/parse_oper.c` (`LookupOperName`), `commands/opclasscmds.c`
//! (`get_opclass_oid`, `get_opfamily_oid`), `common/encnames.c`.
use crate::builtin;
use crate::env::CatalogEnv;
use crate::model::*;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{self, OprKind};

/// Everything about one operator, builtin or user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperInfo {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    /// b'b' infix, b'l' prefix.
    pub kind: u8,
    pub left: Oid,
    pub right: Oid,
    pub result: Oid,
    pub proc: Oid,
    pub commutator: Oid,
    pub negator: Oid,
    pub restrict: Oid,
    pub join: Oid,
    pub can_merge: bool,
    pub can_hash: bool,
    pub builtin: bool,
}

impl OperInfo {
    fn from_user(o: &Operator) -> OperInfo {
        OperInfo {
            oid: o.oid,
            name: o.name.clone(),
            namespace: o.namespace,
            owner: o.owner,
            kind: o.kind,
            left: o.left,
            right: o.right,
            result: o.result,
            proc: o.proc,
            commutator: o.commutator,
            negator: o.negator,
            restrict: o.restrict,
            join: o.join,
            can_merge: o.can_merge,
            can_hash: o.can_hash,
            builtin: false,
        }
    }
    fn from_builtin(o: &catalog_data::BuiltinOperator) -> OperInfo {
        OperInfo {
            oid: o.oid,
            name: o.name.to_string(),
            namespace: builtin::PG_CATALOG_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            kind: if o.kind == OprKind::Prefix { b'l' } else { b'b' },
            left: o.left,
            right: o.right,
            result: o.result,
            proc: o.proc,
            commutator: o.commutator,
            negator: o.negator,
            restrict: catalog_data::estimators::operator_selectivity(o.oid).0,
            join: catalog_data::estimators::operator_selectivity(o.oid).1,
            can_merge: o.can_merge,
            can_hash: o.can_hash,
            builtin: true,
        }
    }
}

/// An operator family (builtin or user) without its members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpFamilyInfo {
    pub oid: Oid,
    pub method: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
}

/// An operator class (builtin or user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpClassInfo {
    pub oid: Oid,
    pub method: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    pub family: Oid,
    pub input_type: Oid,
    pub is_default: bool,
    pub key_type: Oid,
}

/// A `pg_cast` row (builtin or user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastInfo {
    pub oid: Oid,
    pub source: Oid,
    pub target: Oid,
    pub func: Oid,
    pub context: u8,
    pub method: u8,
    pub builtin: bool,
}

/// A `pg_collation` row (builtin or user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollInfo {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    pub provider: u8,
    pub deterministic: bool,
    pub encoding: i32,
    pub collate: Option<String>,
    pub ctype: Option<String>,
    pub locale: Option<String>,
    pub icu_rules: Option<String>,
    pub version: Option<String>,
    pub builtin: bool,
}

/// A `pg_conversion` row (builtin or user).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvInfo {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    pub for_encoding: i32,
    pub to_encoding: i32,
    pub proc: Oid,
    pub is_default: bool,
    pub builtin: bool,
}

fn cell_oid(c: Option<&str>) -> Oid {
    c.and_then(|s| s.parse::<Oid>().ok()).unwrap_or(0)
}

fn cell_str(c: Option<&str>) -> String {
    c.unwrap_or("").to_string()
}

/// Builtin operator families (`builtin::OPFAMILIES`).
pub fn builtin_opfamilies() -> Vec<OpFamilyInfo> {
    builtin::OPFAMILIES
        .rows
        .iter()
        .map(|r| OpFamilyInfo {
            oid: cell_oid(r.first().copied().flatten()),
            method: cell_oid(r.get(1).copied().flatten()),
            name: cell_str(r.get(2).copied().flatten()),
            namespace: cell_oid(r.get(3).copied().flatten()),
            owner: cell_oid(r.get(4).copied().flatten()),
        })
        .collect()
}

/// Builtin operator classes (`builtin::OPCLASSES`).
pub fn builtin_opclasses() -> Vec<OpClassInfo> {
    builtin::OPCLASSES.rows.iter().map(|r| opclass_of_row(r)).collect()
}

/// The built-in operator class `oid`, without making the others: the planner asks for one class many times over.
fn builtin_opclass(oid: Oid) -> Option<OpClassInfo> {
    builtin::OPCLASSES.rows.iter().find(|r| cell_oid(r.first().copied().flatten()) == oid).map(|r| opclass_of_row(r))
}

fn opclass_of_row(r: &[Option<&str>]) -> OpClassInfo {
    OpClassInfo {
        oid: cell_oid(r.first().copied().flatten()),
        method: cell_oid(r.get(1).copied().flatten()),
        name: cell_str(r.get(2).copied().flatten()),
        namespace: cell_oid(r.get(3).copied().flatten()),
        owner: cell_oid(r.get(4).copied().flatten()),
        family: cell_oid(r.get(5).copied().flatten()),
        input_type: cell_oid(r.get(6).copied().flatten()),
        is_default: r.get(7).copied().flatten() == Some("t"),
        key_type: cell_oid(r.get(8).copied().flatten()),
    }
}

fn coll_from_builtin(c: &builtin::BuiltinCollation) -> CollInfo {
    CollInfo {
        oid: c.oid,
        name: c.name.to_string(),
        namespace: c.namespace,
        owner: c.owner,
        provider: c.provider,
        deterministic: c.deterministic,
        encoding: c.encoding,
        collate: c.collate.map(str::to_string),
        ctype: c.ctype.map(str::to_string),
        locale: c.locale.map(str::to_string),
        icu_rules: c.icu_rules.map(str::to_string),
        version: c.version.map(str::to_string),
        builtin: true,
    }
}

fn coll_from_user(c: &Collation) -> CollInfo {
    CollInfo {
        oid: c.oid,
        name: c.name.clone(),
        namespace: c.namespace,
        owner: c.owner,
        provider: c.provider,
        deterministic: c.deterministic,
        encoding: c.encoding,
        collate: c.collate.clone(),
        ctype: c.ctype.clone(),
        locale: c.locale.clone(),
        icu_rules: c.icu_rules.clone(),
        version: c.version.clone(),
        builtin: false,
    }
}

// ------------------------------------------------------------------ encodings (encnames.c)

/// `pg_enc2name_tbl`: (encoding number, canonical name). Server encodings are < 35 (PG_SQL_ASCII 0 ..
/// PG_KOI8U 34 with the client-only ones after).
pub const ENCODINGS: &[(i32, &str)] = &[
    (0, "SQL_ASCII"),
    (1, "EUC_JP"),
    (2, "EUC_CN"),
    (3, "EUC_KR"),
    (4, "EUC_TW"),
    (5, "EUC_JIS_2004"),
    (6, "UTF8"),
    (7, "MULE_INTERNAL"),
    (8, "LATIN1"),
    (9, "LATIN2"),
    (10, "LATIN3"),
    (11, "LATIN4"),
    (12, "LATIN5"),
    (13, "LATIN6"),
    (14, "LATIN7"),
    (15, "LATIN8"),
    (16, "LATIN9"),
    (17, "LATIN10"),
    (18, "WIN1256"),
    (19, "WIN1258"),
    (20, "WIN866"),
    (21, "WIN874"),
    (22, "KOI8R"),
    (23, "WIN1251"),
    (24, "WIN1252"),
    (25, "ISO_8859_5"),
    (26, "ISO_8859_6"),
    (27, "ISO_8859_7"),
    (28, "ISO_8859_8"),
    (29, "WIN1250"),
    (30, "WIN1253"),
    (31, "WIN1254"),
    (32, "WIN1255"),
    (33, "WIN1257"),
    (34, "KOI8U"),
    (35, "SJIS"),
    (36, "BIG5"),
    (37, "GBK"),
    (38, "UHC"),
    (39, "GB18030"),
    (40, "JOHAB"),
    (41, "SHIFT_JIS_2004"),
];

/// `pg_encname_tbl` aliases (names compared after `clean_encoding_name`: lower-case, only
/// alphanumerics).
const ENCODING_ALIASES: &[(&str, i32)] = &[
    ("abc", 23),
    ("alt", 20),
    ("big5", 36),
    ("cp1250", 29),
    ("cp1251", 23),
    ("cp1252", 24),
    ("cp1253", 30),
    ("cp1254", 31),
    ("cp1255", 32),
    ("cp1256", 18),
    ("cp1257", 33),
    ("cp1258", 19),
    ("cp866", 20),
    ("cp874", 21),
    ("cp932", 35),
    ("cp936", 37),
    ("cp949", 38),
    ("eucjis2004", 5),
    ("eucjp", 1),
    ("euccn", 2),
    ("euckr", 3),
    ("euctw", 4),
    ("gb18030", 39),
    ("gbk", 37),
    ("iso88591", 8),
    ("iso885910", 13),
    ("iso885913", 14),
    ("iso885914", 15),
    ("iso885915", 16),
    ("iso885916", 17),
    ("iso88592", 9),
    ("iso88593", 10),
    ("iso88594", 11),
    ("iso88595", 25),
    ("iso88596", 26),
    ("iso88597", 27),
    ("iso88598", 28),
    ("iso88599", 12),
    ("johab", 40),
    ("koi8", 22),
    ("koi8r", 22),
    ("koi8u", 34),
    ("latin1", 8),
    ("latin10", 17),
    ("latin2", 9),
    ("latin3", 10),
    ("latin4", 11),
    ("latin5", 12),
    ("latin6", 13),
    ("latin7", 14),
    ("latin8", 15),
    ("latin9", 16),
    ("mskanji", 35),
    ("muleinternal", 7),
    ("shiftjis", 35),
    ("shiftjis2004", 41),
    ("sjis", 35),
    ("sqlascii", 0),
    ("tcvn", 19),
    ("tcvn5712", 19),
    ("uhc", 38),
    ("unicode", 6),
    ("utf8", 6),
    ("vscii", 19),
    ("win", 23),
    ("win1250", 29),
    ("win1251", 23),
    ("win1252", 24),
    ("win1253", 30),
    ("win1254", 31),
    ("win1255", 32),
    ("win1256", 18),
    ("win1257", 33),
    ("win1258", 19),
    ("win866", 20),
    ("win874", 21),
    ("win932", 35),
    ("win936", 37),
    ("win949", 38),
    ("win950", 36),
    ("windows1250", 29),
    ("windows1251", 23),
    ("windows1252", 24),
    ("windows1253", 30),
    ("windows1254", 31),
    ("windows1255", 32),
    ("windows1256", 18),
    ("windows1257", 33),
    ("windows1258", 19),
    ("windows866", 20),
    ("windows874", 21),
    ("windows932", 35),
    ("windows936", 37),
    ("windows949", 38),
    ("windows950", 36),
];

/// PG `pg_char_to_encoding`: -1 for unknown names.
pub fn encoding_number(name: &str) -> i32 {
    let clean: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    ENCODING_ALIASES.iter().find(|(n, _)| *n == clean).map(|(_, e)| *e).unwrap_or(-1)
}

/// PG `pg_encoding_to_char`: "" for unknown numbers.
pub fn encoding_name(enc: i32) -> &'static str {
    ENCODINGS.iter().find(|(e, _)| *e == enc).map(|(_, n)| *n).unwrap_or("")
}

// ------------------------------------------------------------------ languages

fn builtin_language(l: &builtin::BuiltinLanguage, acl: Option<&Acl>) -> Language {
    Language {
        oid: l.oid,
        name: l.name.to_string(),
        owner: l.owner,
        is_pl: l.is_pl,
        trusted: l.trusted,
        call_handler: l.call_handler,
        inline_handler: l.inline_handler,
        validator: l.validator,
        acl: acl.cloned(),
    }
}

/// What runs the functions of a language. PG calls the language's handler, so the engine follows
/// the handler and not the language's name: a language made with
/// `CREATE LANGUAGE x HANDLER plpgsql_call_handler` is PL/pgSQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageEngine {
    Internal,
    C,
    Sql,
    PlPgSql,
    /// A handler PGArbor has no engine for.
    Unknown,
}

impl Language {
    pub fn engine(&self) -> LanguageEngine {
        match (self.oid, self.call_handler) {
            (builtin::LANG_INTERNAL, _) => LanguageEngine::Internal,
            (builtin::LANG_C, _) => LanguageEngine::C,
            (builtin::LANG_SQL, _) => LanguageEngine::Sql,
            (_, builtin::PLPGSQL_CALL_HANDLER) => LanguageEngine::PlPgSql,
            _ => LanguageEngine::Unknown,
        }
    }
}

/// 42704 `language "x" does not exist`.
pub fn language_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("language \"{name}\" does not exist"))
}

#[path = "ext_snapshot.rs"]
mod ext_snapshot;
#[path = "ext_env.rs"]
mod ext_env;
pub use self::ext_env::{access_method_does_not_exist, opclass_does_not_exist, opfamily_does_not_exist};

/// `getObjectDescription` for the extensibility classes (and collations/casts/extensions, builtin or
/// user). `None` when `addr.class` is not one of them; `Some(None)` when the object is missing.
pub fn describe_ext(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Option<Option<String>>> {
    let oid = addr.oid;
    let s = match addr.class {
        ObjClass::Operator => env.format_operator(oid).map(|o| format!("operator {o}")),
        ObjClass::OpClass => match env.opclass_info(oid) {
            Some(c) => env
                .format_opclass(oid)
                .zip(env.access_method_display_name(c.method))
                .map(|(n, am)| format!("operator class {n} for access method {am}")),
            None => None,
        },
        ObjClass::OpFamily => env.opfamily_description(oid),
        ObjClass::AmOp => env.amop_row(oid).map(|(fam, row)| format!(
                "operator {} ({}, {}) of {}: {}",
                row.strategy,
                pgarbor_types::names::display_name(env, row.lefttype),
                pgarbor_types::names::display_name(env, row.righttype),
                env.opfamily_description(fam).unwrap_or_default(),
                env.format_operator(row.operator).unwrap_or_default()
            )),
        ObjClass::AmProc => match env.amproc_row(oid) {
            Some((fam, row)) => {
                let proc = crate::describe::describe(env, &ObjectAddress::proc(row.proc))?
                    .map(|d| d.trim_start_matches("function ").to_string())
                    .unwrap_or_else(|| row.proc.to_string());
                Some(format!(
                    "function {} ({}, {}) of {}: {}",
                    row.procnum,
                    pgarbor_types::names::display_name(env, row.lefttype),
                    pgarbor_types::names::display_name(env, row.righttype),
                    env.opfamily_description(fam).unwrap_or_default(),
                    proc
                ))
            }
            None => None,
        },
        ObjClass::EventTrigger => {
            env.snapshot().event_triggers().find(|t| t.oid == oid).map(|t| format!("event trigger {}", t.name))
        }
        ObjClass::Publication => {
            env.snapshot().publications().into_iter().find(|p| p.oid == oid).map(|p| format!("publication {}", p.name))
        }
        ObjClass::Subscription => {
            env.snapshot().subscriptions().into_iter().find(|s| s.oid == oid).map(|s| format!("subscription {}", s.name))
        }
        ObjClass::PublicationRel => {
            let snap = env.snapshot();
            let Some(row) = snap.publication_rels().into_iter().find(|p| p.oid == oid) else { return Ok(Some(None)) };
            let publication = snap.publications().into_iter().find(|p| p.oid == row.publication);
            let relation = crate::describe::describe(env, &ObjectAddress::relation(row.relid))?;
            publication.zip(relation).map(|(p, rel)| format!("publication of {rel} in publication {}", p.name))
        }
        ObjClass::PublicationNamespace => {
            let snap = env.snapshot();
            let Some(row) = snap.publication_schemas().into_iter().find(|p| p.oid == oid) else { return Ok(Some(None)) };
            let publication = snap.publications().into_iter().find(|p| p.oid == row.publication);
            let schema = snap.namespace(row.schema).map(|n| n.name.clone());
            publication.zip(schema).map(|(p, s)| format!("publication of schema {s} in publication {}", p.name))
        }
        ObjClass::Conversion => env.format_conversion(oid).map(|n| format!("conversion {n}")),
        ObjClass::Collation => env.format_collation(oid).map(|n| format!("collation {n}")),
        ObjClass::Cast => env.cast_info(oid).map(|c| format!("cast from {} to {}", pgarbor_types::names::display_name(env, c.source), pgarbor_types::names::display_name(env, c.target))),
        ObjClass::Extension => match env.snapshot().user_extension(oid) {
            Some(e) => Some(format!("extension {}", e.name)),
            None => env.snapshot().builtin_extensions().find(|e| e.oid == oid).map(|e| format!("extension {}", e.name)),
        },
        ObjClass::TsConfig => match env.ts_config_by_oid(oid) {
            Some(c) => Some(format!("text search configuration {}", env.ts_display_name(c.namespace, &c.name, env.ts_config_is_visible(oid)?)?)),
            None => None,
        },
        ObjClass::TsDictionary => match env.ts_dict_by_oid(oid) {
            Some(d) => Some(format!("text search dictionary {}", env.ts_display_name(d.namespace, &d.name, env.ts_dict_is_visible(oid)?)?)),
            None => None,
        },
        ObjClass::TsParser => match env.ts_parser_by_oid(oid) {
            Some(p) => Some(format!("text search parser {}", env.ts_display_name(p.namespace, &p.name, env.ts_parser_is_visible(oid)?)?)),
            None => None,
        },
        ObjClass::TsTemplate => match env.ts_template_by_oid(oid) {
            Some(t) => Some(format!("text search template {}", env.ts_display_name(t.namespace, &t.name, env.ts_template_is_visible(oid)?)?)),
            None => None,
        },
        ObjClass::Statistic => env.format_statistic(oid)?.map(|n| format!("statistics object {n}")),
        ObjClass::Language => env.snapshot().language(oid).map(|l| format!("language {}", l.name)),
        ObjClass::ForeignDataWrapper => env.snapshot().foreign_wrapper(oid).map(|w| format!("foreign-data wrapper {}", w.name)),
        ObjClass::ForeignServer => env.snapshot().foreign_server(oid).map(|s| format!("server {}", s.name)),
        ObjClass::UserMapping => user_mapping_identity(env, oid).map(|(user, server)| format!("user mapping for {user} on server {server}")),
        ObjClass::Transform => env.snapshot().transform(oid).map(|t| format!(
                "transform for {} language {}",
                pgarbor_types::names::display_name(env, t.type_oid),
                env.snapshot().language(t.language).map(|l| l.name).unwrap_or_default()
            )),
        _ => return Ok(None),
    };
    Ok(Some(s))
}

/// The role and server names of a user mapping.
pub fn user_mapping_identity(env: &CatalogEnv, oid: Oid) -> Option<(String, String)> {
    let snap = env.snapshot();
    let mapping = snap.user_mappings().find(|m| m.oid == oid)?;
    let server = snap.foreign_server(mapping.server)?;
    Some((snap.mapping_user_name(mapping.user), server.name.clone()))
}

/// `pg_identify_object(...).type` words for the classes of [`describe_ext`].
pub fn type_description_ext(env: &CatalogEnv, addr: &ObjectAddress) -> Option<Option<&'static str>> {
    let oid = addr.oid;
    Some(match addr.class {
        ObjClass::Operator => env.operator_info(oid).map(|_| "operator"),
        ObjClass::OpClass => env.opclass_info(oid).map(|_| "operator class"),
        ObjClass::OpFamily => env.opfamily_info(oid).map(|_| "operator family"),
        ObjClass::AmOp => env.amop_row(oid).map(|_| "operator of access method"),
        ObjClass::AmProc => env.amproc_row(oid).map(|_| "function of access method"),
        ObjClass::Conversion => env.conversion_info(oid).map(|_| "conversion"),
        ObjClass::EventTrigger => env.snapshot().event_triggers().find(|t| t.oid == oid).map(|_| "event trigger"),
        ObjClass::Publication => env.snapshot().publications().into_iter().find(|p| p.oid == oid).map(|_| "publication"),
        ObjClass::Subscription => env.snapshot().subscriptions().into_iter().find(|s| s.oid == oid).map(|_| "subscription"),
        ObjClass::PublicationRel => {
            env.snapshot().publication_rels().into_iter().find(|p| p.oid == oid).map(|_| "publication relation")
        }
        ObjClass::PublicationNamespace => {
            env.snapshot().publication_schemas().into_iter().find(|p| p.oid == oid).map(|_| "publication namespace")
        }
        ObjClass::Collation => env.collation_info(oid).map(|_| "collation"),
        ObjClass::Cast => env.cast_info(oid).map(|_| "cast"),
        ObjClass::Extension => env.extension_name(oid).map(|_| "extension"),
        ObjClass::TsConfig => env.ts_config_by_oid(oid).map(|_| "text search configuration"),
        ObjClass::Statistic => env.snapshot().statistic_ext(oid).map(|_| "statistics object"),
        ObjClass::TsDictionary => env.ts_dict_by_oid(oid).map(|_| "text search dictionary"),
        ObjClass::TsParser => env.ts_parser_by_oid(oid).map(|_| "text search parser"),
        ObjClass::TsTemplate => env.ts_template_by_oid(oid).map(|_| "text search template"),
        ObjClass::Language => env.snapshot().language(oid).map(|_| "language"),
        ObjClass::Transform => env.snapshot().transform(oid).map(|_| "transform"),
        ObjClass::ForeignDataWrapper => env.snapshot().foreign_wrapper(oid).map(|_| "foreign-data wrapper"),
        ObjClass::ForeignServer => env.snapshot().foreign_server(oid).map(|_| "server"),
        ObjClass::UserMapping => user_mapping_identity(env, oid).map(|_| "user mapping"),
        _ => return None,
    })
}

impl CatalogEnv {
    /// Extension name by OID (builtin or user).
    pub fn extension_name(&self, oid: Oid) -> Option<String> {
        if let Some(e) = self.snapshot().user_extension(oid) {
            return Some(e.name.clone());
        }
        self.snapshot().builtin_extensions().find(|e| e.oid == oid).map(|e| e.name.to_string())
    }

    /// `(owner, must-be-owner word, bare name)` of an extensibility object; `None` for other classes
    /// or missing objects. Builtin objects belong to the bootstrap superuser.
    pub fn ext_owner_word_name(&self, addr: &ObjectAddress) -> Option<(Oid, &'static str, String)> {
        let oid = addr.oid;
        match addr.class {
            ObjClass::Operator => self.operator_info(oid).map(|o| (o.owner, "operator", o.name)),
            ObjClass::OpClass => self.opclass_info(oid).map(|c| (c.owner, "operator class", c.name)),
            ObjClass::OpFamily => self.opfamily_info(oid).map(|f| (f.owner, "operator family", f.name)),
            ObjClass::Conversion => self.conversion_info(oid).map(|c| (c.owner, "conversion", c.name)),
            ObjClass::Collation => self.collation_info(oid).map(|c| (c.owner, "collation", c.name)),
            ObjClass::TsConfig => self.ts_config_by_oid(oid).map(|c| (c.owner, "text search configuration", c.name)),
            ObjClass::Statistic => {
                self.snapshot().statistic_ext(oid).map(|s| (s.owner, "statistics object", s.name.clone()))
            }
            ObjClass::EventTrigger => {
                self.snapshot().event_triggers().find(|t| t.oid == oid).map(|t| (t.owner, "event trigger", t.name.clone()))
            }
            ObjClass::Subscription => {
                self.snapshot().subscriptions().into_iter().find(|s| s.oid == oid).map(|s| (s.owner, "subscription", s.name.clone()))
            }
            ObjClass::Publication => {
                self.snapshot().publications().into_iter().find(|p| p.oid == oid).map(|p| (p.owner, "publication", p.name.clone()))
            }
            ObjClass::TsDictionary => self.ts_dict_by_oid(oid).map(|d| (d.owner, "text search dictionary", d.name)),
            ObjClass::Language => self.snapshot().language(oid).map(|l| (l.owner, "language", l.name)),
            ObjClass::ForeignDataWrapper => {
                self.snapshot().foreign_wrapper(oid).map(|w| (w.owner, "foreign-data wrapper", w.name.clone()))
            }
            ObjClass::ForeignServer => self.snapshot().foreign_server(oid).map(|s| (s.owner, "foreign server", s.name.clone())),
            ObjClass::Extension => match self.snapshot().user_extension(oid) {
                Some(e) => Some((e.owner, "extension", e.name.clone())),
                None => self.snapshot().builtin_extensions().find(|e| e.oid == oid).map(|e| (e.owner, "extension", e.name.to_string())),
            },
            _ => None,
        }
    }
}
