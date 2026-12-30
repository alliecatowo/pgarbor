//! AST of the extensibility statements parsed by `parser_ext` (amendment pgarbor-sql-05):
//! CREATE/ALTER/DROP OPERATOR [FAMILY|CLASS], AGGREGATE, CAST, CONVERSION, COLLATION, EXTENSION and
//! COMMENT ON for those object kinds. Names are kept as written (`Ident` with quote style) so the
//! binder applies PG's case folding and truncation; positions are 1-based character positions.
pub use pgarbor_catalog::ddl::ext_spec::PubMemberOp;
use sqlparser::ast::{DataType, Expr, Ident, ObjectName, OperateFunctionArg, UserDefinedTypeRepresentation};

/// A possibly schema-qualified operator name (`schema.===`).
#[derive(Clone, Debug, PartialEq)]
pub struct OperName {
    pub schema: Option<Ident>,
    pub name: String,
    pub pos: Option<u32>,
}

/// `PG def_arg`.
#[derive(Clone, Debug, PartialEq)]
pub enum DefArg {
    /// `func_type`: a type name, which may also be read as a (qualified) function or object name.
    Type(DataType),
    /// `SETOF type`.
    Setof(DataType),
    /// `qual_all_Op`: an operator symbol or `OPERATOR(schema.op)`.
    Operator(OperName),
    /// `NumericOnly` (sign kept).
    Number(String),
    /// `Sconst`.
    String(String),
    /// A reserved keyword (lower-cased) or `NONE` (`"none"`).
    Keyword(String),
}

/// `PG def_elem`: `name [= arg]`; `name` is lower-cased unless quoted.
#[derive(Clone, Debug, PartialEq)]
pub struct DefElem {
    pub name: String,
    pub arg: Option<DefArg>,
    pub pos: Option<u32>,
    /// Position of the argument's first token (PG reports errors about a type argument there).
    pub arg_pos: Option<u32>,
}

/// One operand type of `oper_argtypes`; `None` for `NONE`.
pub type OperArg = Option<DataType>;

/// `operator_with_argtypes`: `name (left, right)`.
#[derive(Clone, Debug, PartialEq)]
pub struct OperSig {
    pub name: OperName,
    pub left: OperArg,
    pub right: OperArg,
}

/// `aggr_args`: `(*)`, `(args)`, `(ORDER BY args)`, `(args ORDER BY args)`.
#[derive(Clone, Debug, PartialEq)]
pub struct AggrArgs {
    /// Every argument declaration in order (direct then ordered), with the duplicated VARIADIC item of
    /// the `(... VARIADIC x ORDER BY VARIADIC x)` form already dropped.
    pub args: Vec<OperateFunctionArg>,
    /// -1 without ORDER BY, else the number of direct arguments before ORDER BY.
    pub order_by_at: i32,
    pub star: bool,
}

/// `aggregate_with_argtypes`.
#[derive(Clone, Debug, PartialEq)]
pub struct AggSig {
    pub name: ObjectName,
    pub args: AggrArgs,
    pub pos: Option<u32>,
}

/// Generic ALTER actions.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterAct {
    Rename(Ident),
    Owner(Ident),
    SetSchema(Ident),
}

/// `opclass_item` / `opclass_drop` of CREATE OPERATOR CLASS / ALTER OPERATOR FAMILY.
#[derive(Clone, Debug, PartialEq)]
pub enum OpClassItem {
    /// `OPERATOR n op [(left, right)] [FOR SEARCH | FOR ORDER BY family]`.
    Operator { number: i32, op: OperName, args: Option<(OperArg, OperArg)>, order_family: Option<ObjectName>, pos: Option<u32> },
    /// `FUNCTION n [(left [, right])] func [(args)]`.
    Function {
        number: i32,
        types: Option<Vec<OperArg>>,
        func: ObjectName,
        func_args: Option<Vec<OperateFunctionArg>>,
        pos: Option<u32>,
    },
    /// `STORAGE type`.
    Storage(DataType),
}

/// `opclass_drop`: `OPERATOR n (types)` / `FUNCTION n (types)`.
#[derive(Clone, Debug, PartialEq)]
pub struct OpFamilyDropItem {
    pub is_operator: bool,
    pub number: i32,
    pub types: Vec<OperArg>,
    pub pos: Option<u32>,
}

/// CREATE CAST method.
#[derive(Clone, Debug, PartialEq)]
pub enum CastMethodAst {
    Function { name: ObjectName, args: Option<Vec<OperateFunctionArg>> },
    WithoutFunction,
    Inout,
}

/// What ALTER EXTENSION ADD/DROP or COMMENT ON names.
#[derive(Clone, Debug, PartialEq)]
pub enum ObjectRef {
    /// TABLE / SEQUENCE / VIEW / MATERIALIZED VIEW / FOREIGN TABLE / INDEX (keyword upper-case).
    Relation { keyword: String, name: ObjectName },
    /// COLUMN table.column (SECURITY LABEL only; COMMENT ON COLUMN is bound by its own path).
    Column(ObjectName),
    /// LARGE OBJECT oid (raw numeric literal, parsed after the provider check).
    LargeObject(String),
    /// TYPE / DOMAIN.
    Type { keyword: String, ty: DataType },
    Schema(Ident),
    /// FUNCTION / PROCEDURE / ROUTINE with optional argument list.
    Routine { keyword: String, name: ObjectName, args: Option<Vec<OperateFunctionArg>> },
    Aggregate(AggSig),
    Operator(OperSig),
    OpClass { name: ObjectName, method: Ident },
    OpFamily { name: ObjectName, method: Ident },
    Cast { source: DataType, target: DataType },
    Conversion(ObjectName),
    EventTrigger(Ident),
    Publication(Ident),
    Subscription(Ident),
    Collation(ObjectName),
    Extension(Ident),
    Statistics(ObjectName),
    Trigger { name: Ident, table: ObjectName },
    Policy { name: Ident, table: ObjectName },
    /// ACCESS METHOD, SERVER, FOREIGN DATA WRAPPER, TEXT SEARCH DICTIONARY / CONFIGURATION (keyword upper-case).
    Named { keyword: String, name: ObjectName },
    /// TRANSFORM FOR type LANGUAGE lang.
    Transform { for_type: DataType, language: Ident },
    /// Other keywords we recognize but do not support as members (`LANGUAGE x`, `SERVER x`, ...).
    Other { keyword: String },
}

/// One extensibility statement.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtStmt {
    /// `CREATE STATISTICS [[IF NOT EXISTS] name] [(kinds)] ON keys FROM relations`.
    CreateStatistics {
        if_not_exists: bool,
        name: Option<ObjectName>,
        kinds: Vec<Ident>,
        keys: Vec<StatsKeyAst>,
        from: Vec<StatsFromAst>,
    },
    AlterStatistics { name: ObjectName, action: AlterAct },
    /// `target = None` for DEFAULT.
    SetStatisticsTarget { name: ObjectName, if_exists: bool, target: Option<i32> },
    DropStatistics { names: Vec<ObjectName>, if_exists: bool, cascade: bool },
    CreateTsConfig { name: ObjectName, defs: Vec<DefElem> },
    AlterTsConfig { name: ObjectName, action: AlterAct },
    MapTsConfig { name: ObjectName, tokens: Vec<Ident>, action: TsMappingAst },
    DropTsConfig { names: Vec<ObjectName>, if_exists: bool, cascade: bool },
    CreateTsDictionary { name: ObjectName, defs: Vec<DefElem> },
    AlterTsDictionaryOptions { name: ObjectName, defs: Vec<DefElem> },
    AlterTsDictionary { name: ObjectName, action: AlterAct },
    DropTsDictionaries { names: Vec<ObjectName>, if_exists: bool, cascade: bool },
    /// `DROP TEXT SEARCH PARSER | TEMPLATE`: only the built-in ones can exist.
    CreateTsSupport { template: bool, name: ObjectName, defs: Vec<DefElem> },
    AlterTsSupport { template: bool, name: ObjectName, action: AlterAct },
    DropTsParsers { template: bool, names: Vec<ObjectName>, if_exists: bool, cascade: bool },
    CreateOperator { name: OperName, defs: Vec<DefElem> },
    AlterOperator { sig: OperSig, action: AlterOperatorAction },
    DropOperator { if_exists: bool, sigs: Vec<OperSig>, cascade: bool },

    CreateAggregate { or_replace: bool, name: ObjectName, args: Option<AggrArgs>, defs: Vec<DefElem>, pos: Option<u32> },
    AlterAggregate { sig: AggSig, action: AlterAct },
    DropAggregate { if_exists: bool, sigs: Vec<AggSig>, cascade: bool },

    CreateOpFamily { name: ObjectName, method: Ident },
    AlterOpFamilyAdd { name: ObjectName, method: Ident, items: Vec<OpClassItem> },
    AlterOpFamilyDrop { name: ObjectName, method: Ident, items: Vec<OpFamilyDropItem> },
    AlterOpFamily { name: ObjectName, method: Ident, action: AlterAct },
    DropOpFamily { if_exists: bool, names: Vec<ObjectName>, method: Ident, cascade: bool },
    CreateOpClass {
        name: ObjectName,
        is_default: bool,
        for_type: DataType,
        method: Ident,
        family: Option<ObjectName>,
        items: Vec<OpClassItem>,
    },
    AlterOpClass { name: ObjectName, method: Ident, action: AlterAct },
    DropOpClass { if_exists: bool, names: Vec<ObjectName>, method: Ident, cascade: bool },

    CreateCast { source: DataType, target: DataType, method: CastMethodAst, context: u8 },
    DropCast { if_exists: bool, source: DataType, target: DataType, cascade: bool },

    CreateConversion { is_default: bool, name: ObjectName, for_encoding: String, to_encoding: String, func: ObjectName },
    AlterConversion { name: ObjectName, action: AlterAct },
    DropConversion { if_exists: bool, names: Vec<ObjectName>, cascade: bool },

    /// `CREATE ACCESS METHOD name TYPE TABLE|INDEX HANDLER handler` (`index` for TYPE INDEX).
    CreateAccessMethod { name: Ident, index: bool, handler: ObjectName },
    /// `DROP ACCESS METHOD [IF EXISTS] name [CASCADE | RESTRICT]`.
    DropAccessMethod { if_exists: bool, names: Vec<Ident>, cascade: bool },
    /// FOREIGN DATA WRAPPER, SERVER and USER MAPPING statements.
    Foreign(ForeignStmt),
    CreateCollation { if_not_exists: bool, name: ObjectName, from: Option<ObjectName>, defs: Vec<DefElem> },
    AlterCollation { name: ObjectName, action: Option<AlterAct> },
    DropCollation { if_exists: bool, names: Vec<ObjectName>, cascade: bool },

    CreateExtension { if_not_exists: bool, name: Ident, schema: Option<Ident>, version: Option<String>, cascade: bool },
    AlterExtensionUpdate { name: Ident, version: Option<String> },
    AlterExtensionSchema { name: Ident, schema: Ident },
    AlterExtensionMember { name: Ident, add: bool, object: ObjectRef },
    DropExtension { if_exists: bool, names: Vec<Ident>, cascade: bool },
    /// `ALTER {FUNCTION | TRIGGER | INDEX | ...} object [NO] DEPENDS ON EXTENSION name`.
    DependsOnExtension { object: ObjectRef, no: bool, extension: Ident },

    /// `CREATE [OR REPLACE] [TRUSTED] LANGUAGE name HANDLER h [INLINE i] [VALIDATOR v | NO VALIDATOR]`.
    /// The form without `HANDLER` is [`ExtStmt::CreateExtension`], as in PG's grammar.
    CreateLanguage {
        or_replace: bool,
        trusted: bool,
        name: Ident,
        handler: ObjectName,
        inline: Option<ObjectName>,
        validator: Option<ObjectName>,
    },
    AlterLanguage { name: Ident, action: AlterAct },
    DropLanguage { if_exists: bool, names: Vec<Ident>, cascade: bool },
    CreateTransform {
        or_replace: bool,
        for_type: DataType,
        language: Ident,
        from_sql: Option<FunctionSig>,
        to_sql: Option<FunctionSig>,
    },
    DropTransform { if_exists: bool, for_type: DataType, language: Ident, cascade: bool },
    CreateEventTrigger { name: Ident, event: Ident, filters: Vec<(Ident, Vec<String>)>, function: ObjectName },
    /// `enabled` is the new `evtenabled` letter; otherwise `action` is RENAME or OWNER.
    AlterEventTrigger { name: Ident, enabled: Option<u8>, action: Option<AlterAct> },
    DropEventTrigger { if_exists: bool, names: Vec<Ident>, cascade: bool },
    CreatePublication { name: Ident, members: PublicationMembers, options: Vec<DefElem> },
    DropPublication { if_exists: bool, names: Vec<Ident>, cascade: bool },
    AlterPublicationOptions { name: Ident, options: Vec<DefElem> },
    AlterPublication { name: Ident, action: AlterAct },
    /// ADD / DROP / SET of tables or schemas: not modelled yet.
    AlterPublicationMembers { name: Ident, op: PubMemberOp, objects: Vec<PublicationObject> },
    CreateSubscription { name: Ident, conninfo: String, publications: Vec<Ident>, options: Vec<DefElem> },
    AlterSubscription { name: Ident, change: SubscriptionChange },
    DropSubscription { name: Ident, if_exists: bool },

    Comment { object: ObjectRef, text: Option<String> },

    /// `SECURITY LABEL [FOR provider] ON object IS {'label' | NULL}`. PG looks for the label provider
    /// before it resolves the object; the binder keeps the object unresolved until then.
    SecurityLabel { provider: Option<Ident>, object: ObjectRef, label: Option<String> },
    CreateType { name: ObjectName, body: CreateTypeBody },
    /// `ALTER TYPE name SET (option = value, ...)`.
    AlterTypeSet { name: ObjectName, defs: Vec<DefElem> },
    /// `ALTER TYPE name {ADD | DROP | ALTER} ATTRIBUTE ..., ...` on a composite type.
    AlterTypeAttributes { name: ObjectName, actions: Vec<AttributeAction> },
}

/// What follows the name in CREATE TYPE.
#[derive(Clone, Debug, PartialEq)]
pub enum CreateTypeBody {
    /// Nothing: a shell type.
    Shell,
    /// `(option = value, ...)`.
    Base(Vec<DefElem>),
    /// `AS RANGE (option = value, ...)`.
    Range(Vec<DefElem>),
    /// `AS ENUM (...)` or `AS (attribute type, ...)`.
    Listed(UserDefinedTypeRepresentation),
}

/// One `alter_type_cmd` with its CASCADE / RESTRICT.
#[derive(Clone, Debug, PartialEq)]
pub struct AttributeAction {
    pub kind: AttributeChange,
    pub cascade: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AttributeChange {
    Add { name: Ident, data_type: DataType, collation: Option<ObjectName> },
    Drop { if_exists: bool, name: Ident },
    AlterType { name: Ident, data_type: DataType, collation: Option<ObjectName> },
}

/// `function_with_argtypes`: a function name with its argument list, `None` when none is written.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionSig {
    pub name: ObjectName,
    pub args: Option<Vec<OperateFunctionArg>>,
}

/// `stats_param` of CREATE STATISTICS.
#[allow(clippy::large_enum_variant, reason = "Public AST enum StatsKeyAst; boxing Expr would break downstream callers.")]
#[derive(Clone, Debug, PartialEq)]
pub enum StatsKeyAst {
    Column(Ident),
    /// A function call or a parenthesized expression.
    Expr(Expr),
}

/// One item of CREATE STATISTICS ... FROM.
#[derive(Clone, Debug, PartialEq)]
pub enum StatsFromAst {
    Relation { name: ObjectName, alias: Option<Ident> },
    /// A join, sub-select, function, ...: parses, but only plain relations are allowed.
    Other,
}

/// ALTER OPERATOR actions.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterOperatorAction {
    Owner(Ident),
    SetSchema(Ident),
    /// `SET (option [= value|NONE], ...)`; `arg = None` for `NONE` or a bare option.
    Set(Vec<DefElem>),
}

/// Changes to the ordered dictionary chain for one or more token types.
#[derive(Clone, Debug, PartialEq)]
pub enum TsMappingAst {
    Drop { if_exists: bool },
    Set { overwrite: bool, dictionaries: Vec<ObjectName> },
    Replace { old: ObjectName, new: ObjectName },
}

/// One element of `OPTIONS (...)`; `value` is empty for DROP.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionElem {
    pub action: pgarbor_catalog::ddl::foreign::OptionAction,
    pub name: Ident,
    pub value: String,
}

/// `HANDLER f | NO HANDLER | VALIDATOR f | NO VALIDATOR`, with its cursor position.
#[derive(Clone, Debug, PartialEq)]
pub struct WrapperFunction {
    pub validator: bool,
    /// `None` for the NO forms.
    pub function: Option<ObjectName>,
    pub pos: Option<u32>,
}

/// Statements on foreign data objects. `user` is a role name, `CURRENT_USER` or the like.
#[derive(Clone, Debug, PartialEq)]
pub enum ForeignStmt {
    Wrapper { create: bool, name: Ident, functions: Vec<WrapperFunction>, options: Vec<OptionElem> },
    CreateServer {
        if_not_exists: bool,
        name: Ident,
        server_type: Option<String>,
        version: Option<String>,
        wrapper: Ident,
        options: Vec<OptionElem>,
    },
    /// `version` is `Some(None)` for `VERSION NULL`.
    AlterServer { name: Ident, version: Option<Option<String>>, options: Vec<OptionElem> },
    CreateMapping { if_not_exists: bool, user: Ident, server: Ident, options: Vec<OptionElem> },
    AlterMapping { user: Ident, server: Ident, options: Vec<OptionElem> },
    DropMapping { if_exists: bool, user: Ident, server: Ident },
    Alter { server: bool, name: Ident, action: AlterAct },
    Drop { server: bool, if_exists: bool, names: Vec<Ident>, cascade: bool },
    /// `ALTER [FOREIGN] TABLE t OPTIONS (...), ALTER c OPTIONS (...)`; `None` is the table itself.
    TableOptions { foreign: bool, if_exists: bool, table: ObjectName, actions: Vec<(Option<Ident>, Vec<OptionElem>)> },
    /// Mixed `ALTER [FOREIGN] TABLE` combining `OPTIONS` / `ALTER [COLUMN] c OPTIONS` with other actions.
    TableMixed {
        foreign: bool,
        alter: Box<crate::parser::RawStatement>,
        slots: Vec<Option<(Option<Ident>, Vec<OptionElem>)>>,
    },
    /// `IMPORT FOREIGN SCHEMA remote [LIMIT TO (..) | EXCEPT (..)] FROM SERVER server INTO local [OPTIONS (..)]`.
    ImportSchema { server: Ident, remote_schema: Ident, limit: ImportLimit, local_schema: Ident, options: Vec<OptionElem> },
}

/// The table filter of IMPORT FOREIGN SCHEMA.
#[derive(Clone, Debug, PartialEq)]
pub enum ImportLimit {
    All,
    Only(Vec<Ident>),
    Except(Vec<Ident>),
}

/// What an ALTER SUBSCRIPTION changes.
#[derive(Clone, Debug, PartialEq)]
pub enum SubscriptionChange {
    Set(Vec<DefElem>),
    Enable(bool),
    Connection(String),
    /// `add` is `None` for SET PUBLICATION.
    Publications { add: Option<bool>, publications: Vec<Ident>, options: Vec<DefElem> },
    Refresh(Vec<DefElem>),
    Skip(Vec<DefElem>),
    Object(AlterAct),
}

/// What a CREATE PUBLICATION names after `FOR`.
#[derive(Clone, Debug, PartialEq)]
pub enum PublicationMembers {
    /// No `FOR` clause.
    None,
    /// `FOR ALL TABLES`.
    AllTables,
    /// `FOR TABLE ...` and `FOR TABLES IN SCHEMA ...`.
    Listed(Vec<PublicationObject>),
}

/// One `PublicationObjSpec` after `preprocess_pubobj_list`.
#[derive(Clone, Debug, PartialEq)]
pub enum PublicationObject {
    Table { name: ObjectName, only: bool, columns: Option<Vec<Ident>>, filter: Option<Box<Expr>> },
    /// `None` is `CURRENT_SCHEMA`.
    Schema(Option<Ident>),
}
