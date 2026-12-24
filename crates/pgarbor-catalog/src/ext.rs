//! Lookups of extensibility objects (amendment pgarbor-catalog-09): operators, aggregate
//! definitions, operator families / classes, casts, conversions, collations, extensions, access
//! methods and encodings. Builtin rows come from `pgarbor_types::catalog_data` and `crate::builtin`;
//! user rows from `CatalogData::ext` (`ExtObject`).
//!
//! PG references: `catalog/namespace.c` (`OpernameGetOprid`, `OpernameGetCandidates`,
//! `OperatorIsVisible`, `OpclassnameGetOpcid`, `OpfamilynameGetOpfid`, `CollationGetCollid`,
//! `ConversionGetConid`), `parser/parse_oper.c` (`LookupOperName`), `commands/opclasscmds.c`
//! (`get_opclass_oid`, `get_opfamily_oid`), `common/encnames.c`.
use crate::stored_names::{ambiguous, NameUse};
use crate::builtin;
use crate::env::CatalogEnv;
use crate::model::*;
use crate::snapshot::{CatalogSnapshot, UserTypeRef};
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::catalog_data::{self, BuiltinProc, CastContext, CastMethod, OprKind};
use pgarbor_types::names::display_name;
use pgarbor_types::resolve::oper::OperCandidate;
use pgarbor_types::text::format::quote_identifier;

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

// ------------------------------------------------------------------ snapshot accessors

impl CatalogSnapshot {
    /// User-defined access methods (`CREATE ACCESS METHOD`), by OID.
    pub fn user_access_methods(&self) -> Vec<AccessMethod> {
        let mut out: Vec<AccessMethod> = self
            .ext_objects()
            .filter_map(|e| match e {
                ExtObject::AccessMethod(a) => Some(a.clone()),
                _ => None,
            })
            .collect();
        out.sort_by_key(|a| a.oid);
        out
    }
    /// User-defined access method by (already folded) name.
    /// For a setting that names a catalog object (`default_table_access_method`,
    /// `default_tablespace`): what to report when the object is missing (PG's check hooks). A
    /// statement that only stores the value turns this into a notice.
    pub fn missing_setting_object(&self, name: &str, value: &str) -> Result<Option<String>> {
        if name.eq_ignore_ascii_case("default_tablespace") {
            let exists = value.is_empty() || self.tablespace_by_name(value).is_some();
            return Ok((!exists).then(|| format!("tablespace \"{value}\" does not exist")));
        }
        if !name.eq_ignore_ascii_case("default_table_access_method") || value == "heap" {
            return Ok(None);
        }
        if value.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"default_table_access_method\": \"{value}\""),
            )
            .with_detail("\"default_table_access_method\" cannot be empty."));
        }
        let index = match self.user_access_method_by_name(value) {
            Some(am) => am.index,
            None if crate::builtin::ACCESS_METHODS.iter().any(|a| a.name == value) => true,
            None => return Ok(Some(format!("table access method \"{value}\" does not exist"))),
        };
        if index {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("access method \"{value}\" is not of type TABLE"),
            ));
        }
        Ok(None)
    }

    /// [`Self::missing_setting_object`] as `SET` reports it.
    pub fn check_setting_object(&self, name: &str, value: &str) -> Result<()> {
        let Some(missing) = self.missing_setting_object(name, value)? else { return Ok(()) };
        let mut detail: String = missing.chars().take(1).flat_map(char::to_uppercase).collect();
        detail.extend(missing.chars().skip(1));
        detail.push('.');
        Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{}\": \"{value}\"", name.to_ascii_lowercase()),
        )
        .with_detail(detail))
    }

    pub fn user_access_method_by_name(&self, name: &str) -> Option<AccessMethod> {
        self.user_access_methods().into_iter().find(|a| a.name == name)
    }
    /// Every persisted extensibility object, ordered by key OID.
    pub fn ext_objects(&self) -> impl Iterator<Item = &ExtObject> {
        self.data().ext.values()
    }
    pub fn user_operators(&self) -> impl Iterator<Item = &Operator> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Operator(o) => Some(o),
            _ => None,
        })
    }
    pub fn user_operator(&self, oid: Oid) -> Option<&Operator> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Operator(o)) => Some(o),
            _ => None,
        }
    }
    pub fn aggregate_def(&self, fnoid: Oid) -> Option<&AggregateDef> {
        match self.data().ext.get(&fnoid) {
            Some(ExtObject::Aggregate(a)) => Some(a),
            _ => None,
        }
    }
    pub fn user_aggregates(&self) -> impl Iterator<Item = &AggregateDef> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Aggregate(a) => Some(a),
            _ => None,
        })
    }
    pub fn user_opfamilies(&self) -> impl Iterator<Item = &OpFamily> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::OpFamily(f) => Some(f),
            _ => None,
        })
    }
    pub fn user_opfamily(&self, oid: Oid) -> Option<&OpFamily> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::OpFamily(f)) => Some(f),
            _ => None,
        }
    }
    pub fn user_opclasses(&self) -> impl Iterator<Item = &OpClass> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::OpClass(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_opclass(&self, oid: Oid) -> Option<&OpClass> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::OpClass(c)) => Some(c),
            _ => None,
        }
    }
    /// The `pg_parameter_acl` row of a configuration parameter, by its [`crate::acl::parameter_acl_name`].
    pub fn parameter_acl(&self, name: &str) -> Option<&crate::model::ParameterAcl> {
        self.data().parameter_acls.values().find(|p| p.name == name)
    }

    /// `ALTER DEFAULT PRIVILEGES` entries.
    pub fn default_acls(&self) -> impl Iterator<Item = &crate::model::ext::DefaultAcl> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::DefaultAcl(d) => Some(d),
            _ => None,
        })
    }

    pub fn role_settings(&self) -> impl Iterator<Item = &crate::model::ext::RoleSetting> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::RoleSetting(s) => Some(s),
            _ => None,
        })
    }

    /// Event triggers, in the order they fire (by name).
    /// Every `pg_subscription` row, ordered by name.
    pub fn subscriptions(&self) -> Vec<&crate::model::ext::Subscription> {
        let mut rows: Vec<_> = self
            .data()
            .ext
            .values()
            .filter_map(|o| match o {
                ExtObject::Subscription(s) => Some(s),
                _ => None,
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    /// Every `pg_publication_rel` row, in OID order.
    pub fn publication_rels(&self) -> Vec<&crate::model::ext::PublicationRel> {
        let mut rows: Vec<_> = self
            .data()
            .ext
            .values()
            .filter_map(|o| match o {
                ExtObject::PublicationRel(p) => Some(p),
                _ => None,
            })
            .collect();
        rows.sort_by_key(|p| p.oid);
        rows
    }

    /// Every `pg_publication_namespace` row, in OID order.
    pub fn publication_schemas(&self) -> Vec<&crate::model::ext::PublicationSchema> {
        let mut rows: Vec<_> = self
            .data()
            .ext
            .values()
            .filter_map(|o| match o {
                ExtObject::PublicationSchema(p) => Some(p),
                _ => None,
            })
            .collect();
        rows.sort_by_key(|p| p.oid);
        rows
    }

    /// Every `pg_publication` row, ordered by name.
    pub fn publications(&self) -> Vec<&crate::model::ext::Publication> {
        let mut pubs: Vec<_> = self
            .ext_objects()
            .filter_map(|e| match e {
                ExtObject::Publication(p) => Some(p),
                _ => None,
            })
            .collect();
        pubs.sort_by(|a, b| a.name.cmp(&b.name));
        pubs
    }
    pub fn event_triggers(&self) -> impl Iterator<Item = &crate::model::ext::EventTrigger> {
        let mut triggers: Vec<_> = self
            .ext_objects()
            .filter_map(|e| match e {
                ExtObject::EventTrigger(t) => Some(t),
                _ => None,
            })
            .collect();
        triggers.sort_by(|a, b| a.name.cmp(&b.name));
        triggers.into_iter()
    }
    pub fn user_casts(&self) -> impl Iterator<Item = &CastDef> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Cast(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_cast(&self, oid: Oid) -> Option<&CastDef> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Cast(c)) => Some(c),
            _ => None,
        }
    }
    pub fn user_conversions(&self) -> impl Iterator<Item = &Conversion> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Conversion(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_conversion(&self, oid: Oid) -> Option<&Conversion> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Conversion(c)) => Some(c),
            _ => None,
        }
    }
    /// `proacl` of a built-in routine: as GRANT and REVOKE left it, else as initdb set it (None = the default).
    pub fn builtin_routine_acl(&self, oid: Oid) -> Option<Acl> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::BuiltinRoutineAcl(a)) => a.acl.clone(),
            _ => builtin::proc_acl::builtin_proc_acl(oid),
        }
    }
    /// The stored ACL of a built-in language or tablespace (None = the default).
    pub fn builtin_object_acl(&self, oid: Oid) -> Option<&Acl> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::BuiltinObjectAcl(a)) => Some(&a.acl),
            _ => None,
        }
    }
    /// The compiled-in routines of schema `ns` that this database did not drop.
    pub fn builtin_routines(&self, ns: Oid) -> impl Iterator<Item = &'static BuiltinProc> + '_ {
        catalog_data::PROCS
            .iter()
            .chain(catalog_data::PGARBOR_PROCS)
            .filter(move |p| p.namespace == ns && !self.builtin_dropped(p.oid))
    }
    /// `typacl` of a built-in type or of a relation's row type (None = the default).
    pub fn unstored_type_acl(&self, oid: Oid) -> Option<&Acl> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::TypeAcl(a)) => Some(&a.acl),
            _ => None,
        }
    }
    /// The type whose privileges govern the use of `oid` (PG `pg_type_aclmask`): an array's element type and a
    /// multirange's range type, else the type itself.
    pub fn privilege_type(&self, oid: Oid) -> Oid {
        let oid = match self.user_type(oid) {
            Some(UserTypeRef::TypeArray(elem)) => elem,
            Some(UserTypeRef::RowTypeArray(rel)) => self.relation(rel).map_or(oid, |r| r.rowtype),
            Some(_) => oid,
            None => match catalog_data::builtin_type(oid) {
                Some(t) if t.category == b'A' && t.elem != 0 => t.elem,
                _ => oid,
            },
        };
        match self.type_obj(oid).map(|t| &t.def) {
            Some(TypeDef::Multirange { range, .. }) => *range,
            Some(_) => oid,
            None => pgarbor_types::range::builtin_range_of_multirange(oid).unwrap_or(oid),
        }
    }
    /// `typname` of a type that is not an array.
    pub fn type_name(&self, oid: Oid) -> Option<String> {
        if let Some(t) = self.type_obj(oid) {
            return Some(t.name.clone());
        }
        match self.user_type(oid) {
            Some(UserTypeRef::RowType(rel)) => self.relation(rel).map(|r| r.name.clone()),
            Some(_) => None,
            None => catalog_data::builtin_type(oid).map(|t| t.name.to_string()),
        }
    }
    /// Owner and ACL (None = the default) of a type, or `None` when there is no such type.
    pub fn type_owner_acl(&self, oid: Oid) -> Option<(Oid, Option<&Acl>)> {
        if let Some(t) = self.type_obj(oid) {
            return Some((t.owner, t.acl.as_ref()));
        }
        let owner = match self.user_type(oid) {
            Some(UserTypeRef::RowType(rel) | UserTypeRef::RowTypeArray(rel)) => self.relation(rel)?.owner,
            Some(UserTypeRef::TypeArray(elem) | UserTypeRef::Type(elem)) => self.type_obj(elem)?.owner,
            None => catalog_data::builtin_type(oid).map(|_| builtin::BOOTSTRAP_SUPERUSER)?,
        };
        Some((owner, self.unstored_type_acl(oid)))
    }
    /// Built-in collations whose compiled-in row is current. ALTER COLLATION stores a changed one under its own
    /// OID, and it is then one of [`Self::user_collations`].
    pub fn builtin_collations(&self) -> impl Iterator<Item = &'static builtin::BuiltinCollation> + '_ {
        builtin::COLLATIONS.iter().filter(|c| self.user_collation(c.oid).is_none())
    }
    /// Collation by OID (built-in or user).
    pub fn collation_info(&self, oid: Oid) -> Option<CollInfo> {
        match self.user_collation(oid) {
            Some(c) => Some(coll_from_user(c)),
            None => builtin::builtin_collation(oid).map(coll_from_builtin),
        }
    }
    /// Every `pg_collation` row: unchanged built-in ones, then stored ones. Stored rows of built-in collations
    /// come last, where PostgreSQL's heap has the new version of an updated row.
    pub fn all_collations(&self) -> Vec<CollInfo> {
        let (changed, created): (Vec<&Collation>, Vec<&Collation>) =
            self.user_collations().partition(|c| c.oid < FIRST_NORMAL_OID);
        let stored = created.into_iter().chain(changed).map(coll_from_user);
        self.builtin_collations().map(coll_from_builtin).chain(stored).collect()
    }
    /// Built-in conversions whose compiled-in row is current (see [`Self::builtin_collations`]).
    fn builtin_conversion_oids(&self) -> impl Iterator<Item = (Oid, &'static str)> + '_ {
        builtin::ext_rows::CONVERSIONS.iter().filter(|c| self.user_conversion(c.0).is_none()).map(|c| (c.0, c.1))
    }
    pub fn user_collations(&self) -> impl Iterator<Item = &Collation> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Collation(c) => Some(c),
            _ => None,
        })
    }
    pub fn user_collation(&self, oid: Oid) -> Option<&Collation> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Collation(c)) => Some(c),
            _ => None,
        }
    }
    /// How values of the extension base type `oid` compare: the comparison function of its default btree
    /// operator class.
    pub fn type_order(&self, oid: Oid) -> Option<pgarbor_types::contrib::Order> {
        let build = || {
            let classes = self.user_opclasses().filter(|c| c.is_default && c.method == crate::model::IndexMethod::Btree.am_oid());
            let order = |c: &OpClass| {
                let family = self.user_opfamily(c.family)?;
                let mut procs = family.procs.iter();
                let compare = procs.find(|p| p.procnum == 1 && p.lefttype == c.input_type && p.righttype == c.input_type)?;
                pgarbor_types::contrib::Order::from_symbol(&self.function(compare.proc)?.body)
            };
            classes.filter_map(|c| Some((c.input_type, order(c)?))).collect()
        };
        self.inner.type_orders.get_or_init(build).get(&oid).copied()
    }
    /// Whether this database dropped the compiled-in object `oid`.
    pub fn builtin_dropped(&self, oid: Oid) -> bool {
        matches!(self.data().ext.get(&oid), Some(ExtObject::DroppedBuiltin(_)))
    }
    /// The compiled-in extensions this database still has.
    pub fn builtin_extensions(&self) -> impl Iterator<Item = &'static builtin::BuiltinExtension> + '_ {
        builtin::EXTENSIONS.iter().filter(|e| !self.builtin_dropped(e.oid))
    }
    /// The version of the installed extension `name`.
    pub fn installed_extension_version(&self, name: &str) -> Option<&str> {
        let made = self.user_extensions().find(|e| e.name == name).map(|e| e.version.as_str());
        made.or_else(|| self.builtin_extensions().find(|e| e.name == name).map(|e| e.version))
    }
    pub fn user_extensions(&self) -> impl Iterator<Item = &Extension> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Extension(x) => Some(x),
            _ => None,
        })
    }
    pub fn user_extension(&self, oid: Oid) -> Option<&Extension> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Extension(x)) => Some(x),
            _ => None,
        }
    }
    /// Every `pg_language` row in OID order: the builtin ones, replaced by their stored row when it
    /// was altered, and the user languages.
    pub fn languages(&self) -> Vec<Language> {
        let mut out: Vec<Language> = builtin::LANGUAGES
            .iter()
            .filter(|l| !matches!(self.data().ext.get(&l.oid), Some(ExtObject::Language(_) | ExtObject::DroppedBuiltin(_))))
            .map(|l| builtin_language(l, self.builtin_object_acl(l.oid)))
            .collect();
        out.extend(self.ext_objects().filter_map(|e| match e {
            ExtObject::Language(l) => Some(l.clone()),
            _ => None,
        }));
        out.sort_by_key(|l| l.oid);
        out
    }
    pub fn language(&self, oid: Oid) -> Option<Language> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Language(l)) => Some(l.clone()),
            Some(ExtObject::DroppedBuiltin(_)) => None,
            _ => {
                let builtin = builtin::LANGUAGES.iter().find(|l| l.oid == oid);
                builtin.map(|l| builtin_language(l, self.builtin_object_acl(oid)))
            }
        }
    }
    pub fn language_by_name(&self, name: &str) -> Option<Language> {
        self.languages().into_iter().find(|l| l.name == name)
    }
    pub fn transforms(&self) -> impl Iterator<Item = &Transform> {
        self.ext_objects().filter_map(|e| match e {
            ExtObject::Transform(t) => Some(t),
            _ => None,
        })
    }
    pub fn transform(&self, oid: Oid) -> Option<&Transform> {
        match self.data().ext.get(&oid) {
            Some(ExtObject::Transform(t)) => Some(t),
            _ => None,
        }
    }
    /// The transform of a type in a language (`pg_transform_type_lang_index`).
    pub fn transform_for(&self, type_oid: Oid, language: Oid) -> Option<&Transform> {
        self.transforms().find(|t| t.type_oid == type_oid && t.language == language)
    }
    /// The extension an object is a member of (`pg_depend` deptype `e`).
    pub fn extension_member_of(&self, addr: &ObjectAddress) -> Option<Oid> {
        let whole = addr.whole();
        self.user_extensions().find(|e| e.members.contains(&whole)).map(|e| e.oid)
    }
    /// The operator family that holds `pg_amop` / `pg_amproc` row `oid`, if any.
    pub fn amop_owner(&self, oid: Oid) -> Option<(&OpFamily, bool)> {
        for f in self.user_opfamilies() {
            if f.operators.iter().any(|o| o.oid == oid) {
                return Some((f, true));
            }
            if f.procs.iter().any(|p| p.oid == oid) {
                return Some((f, false));
            }
        }
        None
    }
}

// ------------------------------------------------------------------ env lookups

impl CatalogEnv {
    /// `(namespace, path_pos)` pairs searched for a possibly-qualified name; qualified with a
    /// missing schema → 3F000.
    fn searched_namespaces(&self, schema: Option<&str>) -> Result<Vec<(Oid, u32)>> {
        Ok(match schema {
            Some(s) => {
                vec![(self.namespace_for_use(s)?, 0)]
            }
            None => self.path().routine_path().enumerate().map(|(i, ns)| (ns, i as u32)).collect(),
        })
    }

    /// Operator by OID (builtin or user).
    pub fn operator_info(&self, oid: Oid) -> Option<OperInfo> {
        if let Some(o) = catalog_data::builtin_operator(oid) {
            return Some(OperInfo::from_builtin(o));
        }
        self.snapshot().user_operator(oid).map(OperInfo::from_user)
    }

    /// Every operator (builtin and user) named `name` in namespace `ns`.
    fn operators_in_ns(&self, ns: Oid, name: &str) -> Vec<OperInfo> {
        let mut out = Vec::new();
        if ns == builtin::PG_CATALOG_NAMESPACE {
            out.extend(catalog_data::operators_named(name).map(OperInfo::from_builtin));
        }
        out.extend(self.snapshot().user_operators().filter(|o| o.namespace == ns && o.name == name).map(OperInfo::from_user));
        out
    }

    /// Operators an unqualified `name` can mean among the dependencies of the stored text being
    /// re-bound. Two with the same operand types cannot be told apart.
    fn stored_operators(&self, name: &str) -> Result<Vec<OperInfo>> {
        let deps = self.stored_deps(crate::model::ObjClass::Operator).unwrap_or_default();
        let found = deps
            .into_iter()
            .filter_map(|oid| self.snapshot().user_operator(oid))
            .filter(|o| o.name == name)
            .map(|o| (o.oid, o.namespace))
            .collect();
        let mut out: Vec<OperInfo> = Vec::new();
        for oid in self.unqualified_candidates(name, found, NameUse::Operator) {
            let Some(o) = self.snapshot().user_operator(oid).map(OperInfo::from_user) else { continue };
            if out.iter().any(|p| p.kind == o.kind && p.left == o.left && p.right == o.right) {
                return Err(ambiguous(name));
            }
            out.push(o);
        }
        Ok(out)
    }

    /// Operator resolution candidates for `[schema.]name` (PG `OpernameGetCandidates`): every
    /// operator with that name in the searched namespaces, `path_pos` = namespace position; an
    /// operator hidden by an identical signature earlier in the path is dropped by
    /// `resolve_operator`. Shell operators are included (resolution reports them).
    pub fn operator_candidates(&self, schema: Option<&str>, name: &str) -> Result<Vec<OperCandidate>> {
        let searched = self.searched_namespaces(schema)?;
        let mut out = Vec::new();
        for (ns, pos) in searched {
            for o in self.operators_in_ns(ns, name) {
                out.push(OperCandidate {
                    oid: o.oid,
                    name: o.name.clone(),
                    kind: if o.kind == b'l' { OprKind::Prefix } else { OprKind::Infix },
                    left: o.left,
                    right: o.right,
                    result: o.result,
                    proc: o.proc,
                    commutator: o.commutator,
                    negator: o.negator,
                    path_pos: pos,
                });
            }
        }
        if schema.is_none() {
            let recorded = self.stored_operators(name)?;
            // A recorded operator wins over a builtin of the same signature.
            if !recorded.is_empty() {
                for c in &mut out {
                    c.path_pos = 1;
                }
            }
            for o in recorded {
                out.push(OperCandidate {
                    oid: o.oid,
                    name: o.name.clone(),
                    kind: if o.kind == b'l' { OprKind::Prefix } else { OprKind::Infix },
                    left: o.left,
                    right: o.right,
                    result: o.result,
                    proc: o.proc,
                    commutator: o.commutator,
                    negator: o.negator,
                    path_pos: 0,
                });
            }
        }
        Ok(out)
    }

    /// Exact operator lookup (PG `OpernameGetOprid`): `left = 0` for prefix operators.
    pub fn lookup_operator(&self, schema: Option<&str>, name: &str, left: Oid, right: Oid) -> Result<Option<Oid>> {
        if schema.is_none() {
            if let Some(o) = self.stored_operators(name)?.into_iter().find(|o| o.left == left && o.right == right) {
                return Ok(Some(o.oid));
            }
        }
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(oid) = self.operator_in_namespace(ns, name, left, right) {
                return Ok(Some(oid));
            }
        }
        Ok(None)
    }

    /// The operator with exactly this name and signature in the namespace with OID `ns` (PG `OperatorGet`).
    pub fn operator_in_namespace(&self, ns: Oid, name: &str, left: Oid, right: Oid) -> Option<Oid> {
        self.operators_in_ns(ns, name).into_iter().find(|o| o.left == left && o.right == right).map(|o| o.oid)
    }

    /// PG `OperatorIsVisible`.
    pub fn operator_is_visible(&self, oid: Oid) -> bool {
        let Some(info) = self.operator_info(oid) else { return false };
        if !self.path().effective.contains(&info.namespace) {
            return false;
        }
        match self.lookup_operator(None, &info.name, info.left, info.right) {
            Ok(Some(found)) => found == oid,
            _ => false,
        }
    }

    /// `regoperatorout` text: `name(left,right)` (`NONE` for a missing side), schema-qualified when
    /// the operator is not visible.
    pub fn format_operator(&self, oid: Oid) -> Option<String> {
        let info = self.operator_info(oid)?;
        let mut out = String::new();
        if !self.operator_is_visible(oid) {
            let ns = self.snapshot().namespace(info.namespace).map(|n| n.name.clone()).unwrap_or_default();
            out.push_str(&quote_identifier(&ns).unwrap_or(ns));
            out.push('.');
        }
        out.push_str(&info.name);
        out.push('(');
        if info.left == 0 {
            out.push_str("NONE");
        } else {
            out.push_str(&display_name(self, info.left));
        }
        out.push(',');
        if info.right == 0 {
            out.push_str("NONE");
        } else {
            out.push_str(&display_name(self, info.right));
        }
        out.push(')');
        Some(out)
    }

    /// `regoperout` text: the bare name when it is the only visible operator of that name, else
    /// schema-qualified.
    pub fn format_oper_name(&self, oid: Oid) -> Option<String> {
        let info = self.operator_info(oid)?;
        let cands = self.operator_candidates(None, &info.name).unwrap_or_default();
        if cands.len() == 1 && cands[0].oid == oid {
            return Some(info.name);
        }
        let ns = self.snapshot().namespace(info.namespace).map(|n| n.name.clone()).unwrap_or_default();
        Some(format!("{}.{}", quote_identifier(&ns).unwrap_or(ns), info.name))
    }

    // -------------------------------------------------------------- access methods

    /// Access method OID by name.
    pub fn access_method_oid(&self, name: &str) -> Option<Oid> {
        builtin::ACCESS_METHODS
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.oid)
            .or_else(|| self.snapshot().user_access_method_by_name(name).map(|a| a.oid))
    }
    /// Name of the built-in or user-defined access method `oid`.
    pub fn access_method_display_name(&self, oid: Oid) -> Option<String> {
        builtin::ACCESS_METHODS.iter().find(|a| a.oid == oid).map(|a| a.name.to_string()).or_else(|| {
            self.snapshot().user_access_methods().into_iter().find(|a| a.oid == oid).map(|a| a.name)
        })
    }

    /// Whether access method `oid` is a table access method: `heap` or a user-defined one.
    pub fn is_table_access_method(&self, oid: Oid) -> bool {
        oid == 2 || self.snapshot().user_access_methods().iter().any(|a| a.oid == oid && !a.index)
    }
    /// PG `check_default_table_access_method`: what `SET default_table_access_method` accepts.
    pub fn check_default_table_access_method(&self, name: &str) -> Result<()> {
        let refused = |detail: String| {
            let message = format!("invalid value for parameter \"default_table_access_method\": \"{name}\"");
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, message).with_detail(detail)
        };
        if name.is_empty() {
            return Err(refused("\"default_table_access_method\" cannot be empty.".to_string()));
        }
        match self.access_method_oid(name) {
            None => Err(refused(format!("Table access method \"{name}\" does not exist."))),
            Some(oid) if self.is_table_access_method(oid) => Ok(()),
            Some(_) => Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("access method \"{name}\" is not of type TABLE"),
            )),
        }
    }

    // -------------------------------------------------------------- operator families / classes

    pub fn opfamily_info(&self, oid: Oid) -> Option<OpFamilyInfo> {
        if let Some(f) = self.snapshot().user_opfamily(oid) {
            return Some(OpFamilyInfo {
                oid: f.oid,
                method: f.method,
                name: f.name.clone(),
                namespace: f.namespace,
                owner: f.owner,
            });
        }
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_opfamilies().into_iter().find(|f| f.oid == oid).map(|f| self.current_opfamily(f));
        }
        None
    }

    /// C symbol of a function compiled into the server: a builtin, or a user function in
    /// `LANGUAGE internal`.
    pub fn internal_symbol(&self, func: Oid) -> Option<&str> {
        if let Some(p) = pgarbor_types::catalog_data::builtin_proc(func) {
            return (p.lang == builtin::LANG_INTERNAL).then_some(p.prosrc);
        }
        self.snapshot().function(func).filter(|f| f.language == builtin::LANG_INTERNAL).map(|f| f.body.as_str())
    }

    pub fn opclass_info(&self, oid: Oid) -> Option<OpClassInfo> {
        if let Some(c) = self.snapshot().user_opclass(oid) {
            return Some(OpClassInfo {
                oid: c.oid,
                method: c.method,
                name: c.name.clone(),
                namespace: c.namespace,
                owner: c.owner,
                family: c.family,
                input_type: c.input_type,
                is_default: c.is_default,
                key_type: c.key_type,
            });
        }
        if oid < pgarbor_common::FIRST_NORMAL_OID {
            return builtin_opclass(oid).map(|c| self.current_opclass(c));
        }
        None
    }

    /// The stored name, schema and owner of a built-in that ALTER changed.
    pub fn builtin_named(&self, oid: Oid) -> Option<&crate::model::BuiltinNamed> {
        match self.snapshot().data().ext.get(&oid) {
            Some(ExtObject::BuiltinNamed(b)) => Some(b),
            _ => None,
        }
    }

    fn current_opfamily(&self, mut f: OpFamilyInfo) -> OpFamilyInfo {
        if let Some(b) = self.builtin_named(f.oid) {
            (f.name, f.namespace, f.owner) = (b.name.clone(), b.namespace, b.owner);
        }
        f
    }

    fn current_opclass(&self, mut c: OpClassInfo) -> OpClassInfo {
        if let Some(b) = self.builtin_named(c.oid) {
            (c.name, c.namespace, c.owner) = (b.name.clone(), b.namespace, b.owner);
        }
        c
    }

    /// All operator families (builtin then user).
    pub fn all_opfamilies(&self) -> Vec<OpFamilyInfo> {
        let mut v: Vec<OpFamilyInfo> = builtin_opfamilies().into_iter().filter(|f| self.snapshot().user_opfamily(f.oid).is_none()).map(|f| self.current_opfamily(f)).collect();
        v.extend(self.snapshot().user_opfamilies().map(|f| OpFamilyInfo {
            oid: f.oid,
            method: f.method,
            name: f.name.clone(),
            namespace: f.namespace,
            owner: f.owner,
        }));
        v
    }

    /// All operator classes (builtin then user).
    pub fn all_opclasses(&self) -> Vec<OpClassInfo> {
        let mut v: Vec<OpClassInfo> = builtin_opclasses().into_iter().map(|c| self.current_opclass(c)).collect();
        v.extend(self.snapshot().user_opclasses().filter_map(|c| self.opclass_info(c.oid)));
        v
    }

    /// PG `get_opfamily_oid(amoid, name, missing_ok=true)`.
    pub fn lookup_opfamily(&self, method: Oid, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        let all = self.all_opfamilies();
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(f) = all.iter().find(|f| f.namespace == ns && f.method == method && f.name == name) {
                return Ok(Some(f.oid));
            }
        }
        Ok(None)
    }

    /// PG `get_opclass_oid(amoid, name, missing_ok=true)`.
    pub fn lookup_opclass(&self, method: Oid, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        let all = self.all_opclasses();
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(c) = all.iter().find(|c| c.namespace == ns && c.method == method && c.name == name) {
                return Ok(Some(c.oid));
            }
        }
        Ok(None)
    }

    /// `pg_amop` rows of a family (builtin family: compiled-in rows; user family: its members).
    pub fn family_operators(&self, family: Oid) -> Vec<AmOpEntry> {
        if let Some(f) = self.snapshot().user_opfamily(family) {
            return f.operators.clone();
        }
        builtin::ext_rows::AMOPS
            .iter()
            .filter(|r| r.1 == family)
            .map(|r| AmOpEntry {
                oid: r.0,
                lefttype: r.2,
                righttype: r.3,
                strategy: r.4,
                purpose: r.5,
                operator: r.6,
                sortfamily: r.8,
                opclass: 0,
            })
            .collect()
    }

    /// The families of access method `method` that have `operator` with this strategy number, oldest first.
    pub fn families_of(&self, operator: Oid, method: Oid, strategy: i16) -> Vec<Oid> {
        let search = |purpose: u8| purpose == b's';
        let builtin = builtin::ext_rows::AMOPS.iter().filter(|r| r.6 == operator && r.7 == method && r.4 == strategy && search(r.5) && self.snapshot().user_opfamily(r.1).is_none()).map(|r| r.1);
        let own = |f: &&OpFamily| f.method == method && f.operators.iter().any(|o| o.operator == operator && o.strategy == strategy && search(o.purpose));
        builtin.chain(self.snapshot().user_opfamilies().filter(own).map(|f| f.oid)).collect()
    }

    /// `pg_amproc` rows of a family.
    pub fn family_procs(&self, family: Oid) -> Vec<AmProcEntry> {
        if let Some(f) = self.snapshot().user_opfamily(family) {
            return f.procs.clone();
        }
        builtin::ext_rows::AMPROCS
            .iter()
            .filter(|r| r.1 == family)
            .map(|r| AmProcEntry { oid: r.0, lefttype: r.2, righttype: r.3, procnum: r.4, proc: r.5, opclass: 0 })
            .collect()
    }

    /// Qualified-if-invisible display name for an object in `namespace` (opclass, opfamily,
    /// collation, conversion): visible when the namespace is in the path and no same-named object
    /// earlier in the path (`same_name_ns` lists the namespaces holding that name).
    pub fn ext_display_name(&self, namespace: Oid, name: &str, same_name_ns: &[Oid]) -> String {
        let q = quote_identifier(name).unwrap_or_else(|_| name.to_string());
        let first = self.path().effective.iter().find(|ns| same_name_ns.contains(ns));
        if first == Some(&namespace) {
            return q;
        }
        let ns = self.snapshot().namespace(namespace).map(|n| n.name.clone()).unwrap_or_default();
        format!("{}.{}", quote_identifier(&ns).unwrap_or(ns), q)
    }

    // -------------------------------------------------------------- collations

    /// Collation by OID (builtin or user).
    pub fn collation_info(&self, oid: Oid) -> Option<CollInfo> {
        self.snapshot().collation_info(oid)
    }

    /// Collation usable with the database encoding named `name` in `ns`.
    pub fn collation_in_ns(&self, ns: Oid, name: &str) -> Option<Oid> {
        let encoding = self.database_encoding();
        let icu = crate::ddl::locale::icu_supports_encoding(encoding);
        let usable = |provider: u8, of: i32| if of == -1 { provider != b'i' || icu } else { of == encoding };
        if ns == builtin::PG_CATALOG_NAMESPACE {
            if let Some(c) = self.snapshot().builtin_collations().find(|c| c.name == name && usable(c.provider, c.encoding)) {
                return Some(c.oid);
            }
        }
        self.snapshot().user_collations().find(|c| c.namespace == ns && c.name == name && usable(c.provider, c.encoding)).map(|c| c.oid)
    }

    /// PG `CollationIsVisible`.
    pub fn collation_is_visible(&self, oid: Oid) -> bool {
        let Some(c) = self.collation_info(oid) else { return false };
        for ns in &self.path().effective {
            if let Some(found) = self.collation_in_ns(*ns, &c.name) {
                return found == oid;
            }
        }
        false
    }

    /// `quote_identifier(name)`, schema-qualified when the collation is not visible.
    pub fn format_collation(&self, oid: Oid) -> Option<String> {
        let c = self.collation_info(oid)?;
        let q = quote_identifier(&c.name).unwrap_or_else(|_| c.name.clone());
        if self.collation_is_visible(oid) {
            return Some(q);
        }
        let ns = self.snapshot().namespace(c.namespace).map(|n| n.name.clone()).unwrap_or_default();
        Some(format!("{}.{}", quote_identifier(&ns).unwrap_or(ns), q))
    }

    // -------------------------------------------------------------- conversions

    /// Conversion by OID (builtin or user).
    pub fn conversion_info(&self, oid: Oid) -> Option<ConvInfo> {
        if let Some(c) = self.snapshot().user_conversion(oid) {
            return Some(ConvInfo {
                oid: c.oid,
                name: c.name.clone(),
                namespace: c.namespace,
                owner: c.owner,
                for_encoding: c.for_encoding,
                to_encoding: c.to_encoding,
                proc: c.proc,
                is_default: c.is_default,
                builtin: false,
            });
        }
        builtin::ext_rows::CONVERSIONS.iter().find(|c| c.0 == oid).map(|c| ConvInfo {
            oid: c.0,
            name: c.1.to_string(),
            namespace: builtin::PG_CATALOG_NAMESPACE,
            owner: builtin::BOOTSTRAP_SUPERUSER,
            for_encoding: c.2,
            to_encoding: c.3,
            proc: c.4,
            is_default: c.5,
            builtin: true,
        })
    }

    fn conversion_in_ns(&self, ns: Oid, name: &str) -> Option<Oid> {
        if ns == builtin::PG_CATALOG_NAMESPACE {
            if let Some(c) = self.snapshot().builtin_conversion_oids().find(|c| c.1 == name) {
                return Some(c.0);
            }
        }
        self.snapshot().user_conversions().find(|c| c.namespace == ns && c.name == name).map(|c| c.oid)
    }

    /// PG `get_conversion_oid(name, missing_ok=true)`.
    pub fn lookup_conversion(&self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        for (ns, _) in self.searched_namespaces(schema)? {
            if let Some(o) = self.conversion_in_ns(ns, name) {
                return Ok(Some(o));
            }
        }
        Ok(None)
    }

    /// Every conversion (builtin then user).
    pub fn all_conversions(&self) -> Vec<ConvInfo> {
        let mut v: Vec<ConvInfo> =
            self.snapshot().builtin_conversion_oids().filter_map(|c| self.conversion_info(c.0)).collect();
        v.extend(self.snapshot().user_conversions().filter_map(|c| self.conversion_info(c.oid)));
        v
    }

    // -------------------------------------------------------------- casts

    /// The `pg_cast` row for (source, target): a user cast wins over nothing; builtin casts and user
    /// casts never coexist for one pair (CREATE CAST refuses an existing pair).
    pub fn find_cast(&self, source: Oid, target: Oid) -> Option<CastInfo> {
        if let Some(c) = self.snapshot().user_casts().find(|c| c.source == source && c.target == target) {
            return Some(CastInfo {
                oid: c.oid,
                source: c.source,
                target: c.target,
                func: c.func,
                context: c.context,
                method: c.method,
                builtin: false,
            });
        }
        catalog_data::CASTS.iter().find(|c| c.source == source && c.target == target).map(|c| CastInfo {
            oid: c.oid,
            source: c.source,
            target: c.target,
            func: c.func,
            context: match c.context {
                CastContext::Implicit => b'i',
                CastContext::Assignment => b'a',
                CastContext::Explicit => b'e',
            },
            method: match c.method {
                CastMethod::Function => b'f',
                CastMethod::Binary => b'b',
                CastMethod::InOut => b'i',
            },
            builtin: true,
        })
    }

    /// Cast by OID (builtin or user).
    pub fn cast_info(&self, oid: Oid) -> Option<CastInfo> {
        if let Some(c) = self.snapshot().user_cast(oid) {
            return self.find_cast(c.source, c.target);
        }
        catalog_data::CASTS.iter().find(|c| c.oid == oid).and_then(|c| self.find_cast(c.source, c.target))
    }

    // -------------------------------------------------------------- extensions

    /// Installed extension OID by name (builtin plpgsql or user).
    pub fn extension_oid(&self, name: &str) -> Option<Oid> {
        if let Some(e) = self.snapshot().user_extensions().find(|e| e.name == name) {
            return Some(e.oid);
        }
        self.snapshot().builtin_extensions().find(|e| e.name == name).map(|e| e.oid)
    }
}

/// 42704 `operator class "x" does not exist for access method "btree"`.
pub fn opclass_does_not_exist(name: &str, am: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("operator class \"{name}\" does not exist for access method \"{am}\""),
    )
}

/// 42704 `operator family "x" does not exist for access method "btree"`.
pub fn opfamily_does_not_exist(name: &str, am: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("operator family \"{name}\" does not exist for access method \"{am}\""),
    )
}

/// 42704 `access method "x" does not exist`.
pub fn access_method_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("access method \"{name}\" does not exist"))
}

// ------------------------------------------------------------------ descriptions / ownership

impl CatalogEnv {
    /// Display name of an operator class (qualified when not visible: PG `OpclassIsVisible` looks for
    /// the first same-named class of the same access method along the path).
    pub fn format_opclass(&self, oid: Oid) -> Option<String> {
        let c = self.opclass_info(oid)?;
        let holders: Vec<Oid> =
            self.all_opclasses().iter().filter(|o| o.method == c.method && o.name == c.name).map(|o| o.namespace).collect();
        Some(self.ext_display_name(c.namespace, &c.name, &holders))
    }

    /// Display name of an operator family (PG `OpfamilyIsVisible`).
    pub fn format_opfamily(&self, oid: Oid) -> Option<String> {
        let f = self.opfamily_info(oid)?;
        let holders: Vec<Oid> =
            self.all_opfamilies().iter().filter(|o| o.method == f.method && o.name == f.name).map(|o| o.namespace).collect();
        Some(self.ext_display_name(f.namespace, &f.name, &holders))
    }

    /// Display name of a conversion (PG `ConversionIsVisible`).
    pub fn format_conversion(&self, oid: Oid) -> Option<String> {
        let c = self.conversion_info(oid)?;
        let holders: Vec<Oid> = self.all_conversions().iter().filter(|o| o.name == c.name).map(|o| o.namespace).collect();
        Some(self.ext_display_name(c.namespace, &c.name, &holders))
    }

    /// PG `getOpFamilyDescription`: `operator family x for access method btree`.
    pub fn opfamily_description(&self, oid: Oid) -> Option<String> {
        let f = self.opfamily_info(oid)?;
        let am = self.access_method_display_name(f.method)?;
        Some(format!("operator family {} for access method {am}", self.format_opfamily(oid)?))
    }

    /// `pg_amop` / `pg_amproc` row by OID with its family (builtin rows included).
    pub fn amop_row(&self, oid: Oid) -> Option<(Oid, AmOpEntry)> {
        if let Some((f, true)) = self.snapshot().amop_owner(oid) {
            return f.operators.iter().find(|o| o.oid == oid).map(|o| (f.oid, o.clone()));
        }
        builtin::ext_rows::AMOPS.iter().find(|r| r.0 == oid).map(|r| {
            (
                r.1,
                AmOpEntry {
                    oid: r.0,
                    lefttype: r.2,
                    righttype: r.3,
                    strategy: r.4,
                    purpose: r.5,
                    operator: r.6,
                    sortfamily: r.8,
                    opclass: 0,
                },
            )
        })
    }

    pub fn amproc_row(&self, oid: Oid) -> Option<(Oid, AmProcEntry)> {
        if let Some((f, false)) = self.snapshot().amop_owner(oid) {
            return f.procs.iter().find(|p| p.oid == oid).map(|p| (f.oid, p.clone()));
        }
        builtin::ext_rows::AMPROCS.iter().find(|r| r.0 == oid).map(|r| {
            (r.1, AmProcEntry { oid: r.0, lefttype: r.2, righttype: r.3, procnum: r.4, proc: r.5, opclass: 0 })
        })
    }
}

/// `getObjectDescription` for the extensibility classes (and collations/casts/extensions, builtin or
/// user). `None` when `addr.class` is not one of them; `Some(None)` when the object is missing.
pub fn describe_ext(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Option<Option<String>>> {
    use pgarbor_types::names::format_type;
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
        ObjClass::AmOp => match env.amop_row(oid) {
            Some((fam, row)) => Some(format!(
                "operator {} ({}, {}) of {}: {}",
                row.strategy,
                pgarbor_types::names::display_name(env, row.lefttype),
                pgarbor_types::names::display_name(env, row.righttype),
                env.opfamily_description(fam).unwrap_or_default(),
                env.format_operator(row.operator).unwrap_or_default()
            )),
            None => None,
        },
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
        ObjClass::Cast => match env.cast_info(oid) {
            Some(c) => Some(format!("cast from {} to {}", pgarbor_types::names::display_name(env, c.source), pgarbor_types::names::display_name(env, c.target))),
            None => None,
        },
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
        ObjClass::Transform => match env.snapshot().transform(oid) {
            Some(t) => Some(format!(
                "transform for {} language {}",
                pgarbor_types::names::display_name(env, t.type_oid),
                env.snapshot().language(t.language).map(|l| l.name).unwrap_or_default()
            )),
            None => None,
        },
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
