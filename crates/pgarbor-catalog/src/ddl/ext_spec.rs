//! Inputs of the extensibility DDL (amendment pgarbor-catalog-09). The binder folds identifiers,
//! converts written types to [`TypeName`]s (resolved here, where PG's `typenameTypeId(NULL, ..)`
//! runs: no error position), resolves roles, and leaves every object lookup to the catalog so a
//! statement sees its own earlier effects. One [`ExtDdl`] is one statement; `CatalogTxn::run_ext`
//! executes it.
use pgarbor_common::Oid;
use pgarbor_types::names::TypeName;

/// A folded, possibly schema-qualified name.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct QName {
    pub schema: Option<String>,
    pub name: String,
}

impl QName {
    pub fn new(schema: Option<String>, name: impl Into<String>) -> QName {
        QName { schema, name: name.into() }
    }
    /// `NameListToString`: `schema.name` or `name`.
    pub fn display(&self) -> String {
        match &self.schema {
            Some(s) => format!("{s}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// A `def_arg` value (PG `DefElem.arg`).
#[derive(Clone, Debug, PartialEq)]
pub enum DefVal {
    /// `func_type` (`T_TypeName`): usable as a type or, through its name, as a qualified name.
    Type { tn: TypeName, setof: bool, qname: Option<QName> },
    /// `qual_all_Op` (a name list ending in an operator).
    Oper(QName),
    /// `NumericOnly` (`T_Integer` when it has no `.`/`e`, else `T_Float`).
    Number(String),
    /// `Sconst`, reserved keyword or `NONE` (`T_String`).
    Str(String),
}

/// One option: `name [= value]`.
#[derive(Clone, Debug, PartialEq)]
pub struct DefItem {
    pub name: String,
    pub value: Option<DefVal>,
    /// Position of the option in the statement.
    pub pos: Option<u32>,
    /// Position of the value in the statement, where the value came from the SQL text.
    pub arg_pos: Option<u32>,
}

/// A routine reference with an optional argument type list.
#[derive(Clone, Debug, PartialEq)]
pub struct FuncRef {
    pub name: QName,
    /// `None` = no argument list written.
    pub args: Option<Vec<TypeName>>,
}

/// One operand of an operator signature (`None` = `NONE`).
pub type OperArgType = Option<TypeName>;

/// `name(left, right)`.
#[derive(Clone, Debug, PartialEq)]
pub struct OperRef {
    pub name: QName,
    pub left: OperArgType,
    pub right: OperArgType,
}

/// One aggregate argument declaration.
#[derive(Clone, Debug, PartialEq)]
pub struct AggArgSpec {
    pub name: String,
    pub ty: TypeName,
    /// b'i' (also for no mode) or b'v'.
    pub mode: u8,
    /// IN was written explicitly.
    pub explicit_mode: bool,
}

/// `aggr_args`.
#[derive(Clone, Debug, PartialEq)]
pub struct AggArgsSpec {
    pub args: Vec<AggArgSpec>,
    /// -1 without ORDER BY, else the number of direct arguments.
    pub order_by_at: i32,
    pub star: bool,
}

/// `aggregate_with_argtypes`.
#[derive(Clone, Debug, PartialEq)]
pub struct AggRef {
    pub name: QName,
    pub args: AggArgsSpec,
}

/// Generic ALTER action.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterExt {
    Rename(String),
    Owner(Oid),
    SetSchema(String),
}

/// CREATE OPERATOR CLASS / ALTER OPERATOR FAMILY ADD items.
#[derive(Clone, Debug, PartialEq)]
pub enum OpClassItemSpec {
    Operator { number: i32, op: QName, types: Option<(OperArgType, OperArgType)>, order_family: Option<QName> },
    Function { number: i32, types: Option<Vec<OperArgType>>, func: FuncRef },
    Storage(TypeName),
}

/// ALTER OPERATOR FAMILY DROP items.
#[derive(Clone, Debug, PartialEq)]
pub struct OpFamilyDropSpec {
    pub is_operator: bool,
    pub number: i32,
    pub types: Vec<TypeName>,
}

/// What ALTER SUBSCRIPTION changes.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterSubscription {
    Set(Vec<DefItem>),
    Enable(bool),
    Connection(String),
    /// `add` is `None` for SET PUBLICATION.
    Publications { add: Option<bool>, publications: Vec<String>, options: Vec<DefItem> },
    Refresh { options: Vec<DefItem> },
    Skip(Vec<DefItem>),
    Object(AlterExt),
}

/// The `ADD`, `DROP` or `SET` of ALTER PUBLICATION.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PubMemberOp {
    Add,
    Drop,
    Set,
}

/// One table of a publication object list, resolved by the binder.
#[derive(Clone, Debug, PartialEq)]
pub struct PubTableSpec {
    pub relid: Oid,
    /// The column list as written.
    pub columns: Option<Vec<String>>,
    /// The bound row filter; `DROP` never binds one, it only refuses it (`has_where`).
    pub qual: Option<crate::model::StoredExpr>,
    pub has_where: bool,
}

/// Object designators of COMMENT ON / ALTER EXTENSION ADD|DROP (handled by the catalog for the
/// extensibility kinds; the binder resolves every other kind to an `ObjectAddress`).
#[derive(Clone, Debug, PartialEq)]
pub enum ExtObjRef {
    /// A designator whose lookup failed in the binder. Resolving it returns that error, after the
    /// checks that come before the lookup.
    Unresolved(Box<pgarbor_common::PgError>),
    Operator(OperRef),
    Aggregate(AggRef),
    OpClass { name: QName, method: String },
    OpFamily { name: QName, method: String },
    Cast { source: TypeName, target: TypeName },
    Conversion(QName),
    EventTrigger(String),
    Publication(String),
    Subscription(String),
    Collation(QName),
    Extension(String),
    Statistic(QName),
    Language(String),
    Transform { for_type: TypeName, language: String },
    /// `DOMAIN name`: resolved by the catalog, which rejects every other kind of type (42809).
    Domain(TypeName),
    /// TABLE, VIEW, SEQUENCE, ...: `relkind` is the one the keyword names.
    Relation { keyword: String, name: QName },
    /// A column of a relation or a sequence (`SECURITY LABEL ON COLUMN`).
    Column { table: QName, column: String },
    /// TYPE or DOMAIN.
    Type { domain: bool, name: TypeName },
    Schema(String),
    /// FUNCTION, PROCEDURE or ROUTINE.
    Routine { keyword: String, func: FuncRef },
    Trigger { name: String, table: QName },
    /// `LARGE OBJECT oid` (`SECURITY LABEL ON LARGE OBJECT`).
    LargeObject(Oid),
    /// Already resolved by the binder.
    Address(crate::model::ObjectAddress),
}

impl ExtObjRef {
    /// The kind (if the keyword decides it) and the name that ownership errors of COMMENT and DEPENDS ON EXTENSION
    /// repeat as written. `None` for the kinds they name by the object found.
    pub(crate) fn written(&self) -> Option<(Option<&'static str>, String)> {
        Some(match self {
            ExtObjRef::Operator(o) => (None, o.name.display()),
            ExtObjRef::Aggregate(a) => (Some("aggregate"), a.name.display()),
            ExtObjRef::OpClass { name, method } | ExtObjRef::OpFamily { name, method } => {
                (None, format!("{method}.{}", name.display()))
            }
            ExtObjRef::Conversion(n) | ExtObjRef::Collation(n) | ExtObjRef::Statistic(n) => (None, n.display()),
            ExtObjRef::Publication(n) => (Some("publication"), n.clone()),
            ExtObjRef::Subscription(n) => (Some("subscription"), n.clone()),
            ExtObjRef::Routine { keyword, func } => {
                let word = match keyword.as_str() {
                    "PROCEDURE" => "procedure",
                    "ROUTINE" => "routine",
                    _ => "function",
                };
                (Some(word), func.name.display())
            }
            _ => return None,
        })
    }
}

/// CREATE STATISTICS with its table resolved and its expressions bound.
#[derive(Clone, Debug, PartialEq)]
pub struct StatisticsSpec {
    pub if_not_exists: bool,
    /// `None`: PG derives the name from the table and the keys.
    pub name: Option<QName>,
    /// Kinds as written (folded).
    pub kinds: Vec<String>,
    pub keys: Vec<StatisticsKey>,
    pub relation: Oid,
}

/// One entry of the ON list.
#[derive(Clone, Debug, PartialEq)]
pub enum StatisticsKey {
    /// A column by (folded) name.
    Name(String),
    /// A parenthesized expression that is just a column.
    Column(i16),
    /// An expression with its type and the columns it reads.
    Expr { expr: crate::model::StoredExpr, ty: pgarbor_types::TypeId, columns: Vec<i16> },
}

/// One extensibility statement.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtDdl {
    CreateStatistics(StatisticsSpec),
    AlterStatistics { name: QName, action: AlterExt },
    /// `ALTER STATISTICS .. SET STATISTICS n`; `None` = DEFAULT.
    SetStatisticsTarget { name: QName, if_exists: bool, target: Option<i32> },
    DropStatistics { names: Vec<QName>, if_exists: bool, cascade: bool },
    CreateTsConfig { name: QName, defs: Vec<(String, TsOptionValue)> },
    AlterTsConfig { name: QName, action: AlterExt },
    MapTsConfig { name: QName, tokens: Vec<String>, action: TsMapping },
    DropTsConfig { names: Vec<QName>, if_exists: bool, cascade: bool },
    CreateTsDictionary { name: QName, defs: Vec<(String, Option<TsArg>)> },
    AlterTsDictionaryOptions { name: QName, defs: Vec<(String, Option<TsArg>)> },
    AlterTsDictionary { name: QName, action: AlterExt },
    DropTsDictionaries { names: Vec<QName>, if_exists: bool, cascade: bool },
    CreateTsSupport { template: bool, name: QName, defs: Vec<(String, Option<TsArg>)> },
    AlterTsSupport { template: bool, name: QName, action: AlterExt },
    DropTsParsers { template: bool, names: Vec<QName>, if_exists: bool, cascade: bool },
    CreateOperator { name: QName, defs: Vec<DefItem> },
    AlterOperatorSet { op: OperRef, defs: Vec<DefItem> },
    AlterOperatorOwner { op: OperRef, owner: Oid },
    AlterOperatorSchema { op: OperRef, schema: String },
    DropOperators { if_exists: bool, ops: Vec<OperRef>, cascade: bool },

    CreateAggregate { or_replace: bool, name: QName, args: Option<AggArgsSpec>, defs: Vec<DefItem> },

    CreateOpFamily { name: QName, method: String },
    AlterOpFamilyAdd { name: QName, method: String, items: Vec<OpClassItemSpec> },
    AlterOpFamilyDrop { name: QName, method: String, items: Vec<OpFamilyDropSpec> },
    AlterOpFamily { name: QName, method: String, action: AlterExt },
    DropOpFamilies { if_exists: bool, names: Vec<QName>, method: String, cascade: bool },
    CreateOpClass {
        name: QName,
        is_default: bool,
        for_type: TypeName,
        method: String,
        family: Option<QName>,
        items: Vec<OpClassItemSpec>,
    },
    AlterOpClass { name: QName, method: String, action: AlterExt },
    DropOpClasses { if_exists: bool, names: Vec<QName>, method: String, cascade: bool },

    CreateEventTrigger { name: String, event: String, filters: Vec<(String, Vec<String>)>, function: QName },
    AlterEventTrigger { name: String, enabled: Option<u8>, action: Option<AlterExt> },
    DropEventTriggers { if_exists: bool, names: Vec<String>, cascade: bool },
    CreatePublication { name: String, all_tables: bool, defs: Vec<DefItem>, tables: Vec<PubTableSpec>, schemas: Vec<Oid> },
    AlterPublicationMembers { name: String, op: PubMemberOp, tables: Vec<PubTableSpec>, schemas: Vec<Oid> },
    CreateSubscription { name: String, conninfo: String, publications: Vec<String>, defs: Vec<DefItem> },
    AlterSubscription { name: String, change: AlterSubscription },
    DropSubscription { name: String, if_exists: bool },
    DropPublications { if_exists: bool, names: Vec<String>, cascade: bool },
    AlterPublicationOptions { name: String, defs: Vec<DefItem> },
    AlterPublication { name: String, action: AlterExt },
    CreateCast { source: TypeName, target: TypeName, func: Option<FuncRef>, inout: bool, context: u8 },
    DropCast { if_exists: bool, source: TypeName, target: TypeName, cascade: bool },

    CreateConversion { is_default: bool, name: QName, for_encoding: String, to_encoding: String, func: QName },
    AlterConversion { name: QName, action: AlterExt },
    DropConversions { if_exists: bool, names: Vec<QName>, cascade: bool },

    CreateCollation { if_not_exists: bool, name: QName, from: Option<QName>, defs: Vec<DefItem> },
    AlterCollation { name: QName, action: Option<AlterExt> },
    DropCollations { if_exists: bool, names: Vec<QName>, cascade: bool },

    CreateExtension { if_not_exists: bool, name: String, schema: Option<String>, version: Option<String>, cascade: bool },
    AlterExtensionUpdate { name: String, version: Option<String> },
    AlterExtensionSchema { name: String, schema: String },
    AlterExtensionMember { name: String, add: bool, object: ExtObjRef },
    DependsOnExtension { object: ExtObjRef, no: bool, extension: String, tag: &'static str },
    DropExtensions { if_exists: bool, names: Vec<String>, cascade: bool },

    /// CREATE ACCESS METHOD name TYPE TABLE|INDEX HANDLER handler (`index` for TYPE INDEX).
    CreateAccessMethod { name: String, index: bool, handler: QName },
    /// DROP ACCESS METHOD [IF EXISTS] name [CASCADE | RESTRICT].
    DropAccessMethod { if_exists: bool, names: Vec<String>, cascade: bool },
    /// FOREIGN DATA WRAPPER, SERVER and USER MAPPING statements.
    Foreign(crate::ddl::foreign::ForeignDdl),
    CreateLanguage {
        or_replace: bool,
        trusted: bool,
        name: String,
        handler: QName,
        inline: Option<QName>,
        validator: Option<QName>,
    },
    AlterLanguage { name: String, action: AlterExt },
    DropLanguages { if_exists: bool, names: Vec<String>, cascade: bool },

    CreateTransform {
        or_replace: bool,
        for_type: TypeName,
        language: String,
        from_sql: Option<FuncRef>,
        to_sql: Option<FuncRef>,
    },
    DropTransform { if_exists: bool, for_type: TypeName, language: String, cascade: bool },

    Comment { object: ExtObjRef, text: Option<String> },
    /// SECURITY LABEL: the provider lookup comes first, then the object (`Unresolved` carries a
    /// failed lookup until then), then the owner check and the label (`ddl::seclabel`).
    SecurityLabel { provider: Option<String>, object: ExtObjRef, label: Option<String> },

    CreateType { name: QName, definition: TypeDefinition },
    AlterTypeSet { ty: Oid, defs: Vec<DefItem> },
}

/// The forms of CREATE TYPE that define a type by options.
#[derive(Clone, Debug, PartialEq)]
pub enum TypeDefinition {
    /// `CREATE TYPE name`.
    Shell,
    /// `CREATE TYPE name (option = value, ...)`.
    Base(Vec<DefItem>),
    /// `CREATE TYPE name AS RANGE (option = value, ...)`.
    Range(Vec<DefItem>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum TsOptionValue {
    Name(QName),
    Missing,
    Invalid,
}

/// The value of a dictionary definition element.
#[derive(Clone, Debug, PartialEq)]
pub enum TsArg {
    Name(QName),
    Text(String),
    Number(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum TsMapping {
    Drop { if_exists: bool },
    Set { overwrite: bool, dictionaries: Vec<QName> },
    Replace { old: QName, new: QName },
}

impl ExtDdl {
    /// PG command tag.
    pub fn tag(&self) -> &'static str {
        match self {
            Self::CreateStatistics(_) => "CREATE STATISTICS",
            Self::AlterStatistics { .. } | Self::SetStatisticsTarget { .. } => "ALTER STATISTICS",
            Self::DropStatistics { .. } => "DROP STATISTICS",
            Self::CreateTsConfig { .. } => "CREATE TEXT SEARCH CONFIGURATION",
            Self::CreateType { .. } => "CREATE TYPE",
            Self::AlterTypeSet { .. } => "ALTER TYPE",
            Self::AlterTsConfig { .. } | Self::MapTsConfig { .. } => "ALTER TEXT SEARCH CONFIGURATION",
            Self::DropTsConfig { .. } => "DROP TEXT SEARCH CONFIGURATION",
            Self::CreateTsDictionary { .. } => "CREATE TEXT SEARCH DICTIONARY",
            Self::AlterTsDictionaryOptions { .. } | Self::AlterTsDictionary { .. } => "ALTER TEXT SEARCH DICTIONARY",
            Self::DropTsDictionaries { .. } => "DROP TEXT SEARCH DICTIONARY",
            Self::CreateTsSupport { template: false, .. } => "CREATE TEXT SEARCH PARSER",
            Self::CreateTsSupport { template: true, .. } => "CREATE TEXT SEARCH TEMPLATE",
            Self::AlterTsSupport { template: false, .. } => "ALTER TEXT SEARCH PARSER",
            Self::AlterTsSupport { template: true, .. } => "ALTER TEXT SEARCH TEMPLATE",
            Self::DropTsParsers { template: false, .. } => "DROP TEXT SEARCH PARSER",
            Self::DropTsParsers { template: true, .. } => "DROP TEXT SEARCH TEMPLATE",
            Self::CreateOperator { .. } => "CREATE OPERATOR",
            Self::AlterOperatorSet { .. } | Self::AlterOperatorOwner { .. } | Self::AlterOperatorSchema { .. } => "ALTER OPERATOR",
            Self::DropOperators { .. } => "DROP OPERATOR",
            Self::CreateAggregate { .. } => "CREATE AGGREGATE",
            Self::CreateOpFamily { .. } => "CREATE OPERATOR FAMILY",
            Self::AlterOpFamilyAdd { .. } | Self::AlterOpFamilyDrop { .. } | Self::AlterOpFamily { .. } => "ALTER OPERATOR FAMILY",
            Self::DropOpFamilies { .. } => "DROP OPERATOR FAMILY",
            Self::CreateOpClass { .. } => "CREATE OPERATOR CLASS",
            Self::AlterOpClass { .. } => "ALTER OPERATOR CLASS",
            Self::DropOpClasses { .. } => "DROP OPERATOR CLASS",
            Self::CreateEventTrigger { .. } => "CREATE EVENT TRIGGER",
            Self::AlterEventTrigger { .. } => "ALTER EVENT TRIGGER",
            Self::DropEventTriggers { .. } => "DROP EVENT TRIGGER",
            Self::CreatePublication { .. } => "CREATE PUBLICATION",
            Self::AlterPublicationMembers { .. } => "ALTER PUBLICATION",
            Self::CreateSubscription { .. } => "CREATE SUBSCRIPTION",
            Self::AlterSubscription { .. } => "ALTER SUBSCRIPTION",
            Self::DropSubscription { .. } => "DROP SUBSCRIPTION",
            Self::DropPublications { .. } => "DROP PUBLICATION",
            Self::AlterPublicationOptions { .. } | Self::AlterPublication { .. } => "ALTER PUBLICATION",
            Self::CreateCast { .. } => "CREATE CAST",
            Self::DropCast { .. } => "DROP CAST",
            Self::CreateConversion { .. } => "CREATE CONVERSION",
            Self::AlterConversion { .. } => "ALTER CONVERSION",
            Self::DropConversions { .. } => "DROP CONVERSION",
            Self::CreateCollation { .. } => "CREATE COLLATION",
            Self::AlterCollation { .. } => "ALTER COLLATION",
            Self::DropCollations { .. } => "DROP COLLATION",
            Self::CreateExtension { .. } => "CREATE EXTENSION",
            Self::AlterExtensionUpdate { .. } | Self::AlterExtensionSchema { .. } | Self::AlterExtensionMember { .. } => "ALTER EXTENSION",
            Self::DependsOnExtension { tag, .. } => tag,
            Self::DropExtensions { .. } => "DROP EXTENSION",
            Self::CreateAccessMethod { .. } => "CREATE ACCESS METHOD",
            Self::DropAccessMethod { .. } => "DROP ACCESS METHOD",
            Self::Foreign(stmt) => stmt.tag(),
            Self::CreateLanguage { .. } => "CREATE LANGUAGE",
            Self::AlterLanguage { .. } => "ALTER LANGUAGE",
            Self::DropLanguages { .. } => "DROP LANGUAGE",
            Self::CreateTransform { .. } => "CREATE TRANSFORM",
            Self::DropTransform { .. } => "DROP TRANSFORM",
            Self::Comment { .. } => "COMMENT",
            Self::SecurityLabel { .. } => "SECURITY LABEL",
        }
    }
}
