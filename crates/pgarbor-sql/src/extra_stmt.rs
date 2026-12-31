//! AST for the PostgreSQL statements that `sqlparser` 0.63 cannot parse. Plain data, fully
//! implemented, frozen (v1). Produced by `parser_extra::parse_extra` (lease SQL-02), bound by
//! `binder::utility` / `binder::ddl_alter_other` / `binder::ddl_objects`.
//!
//! `sqlparser`'s `Statement` has no variant for these PostgreSQL commands, and its parser turns
//! them into a generic "Expected: an SQL statement, found: REFRESH" error. PostgreSQL accepts them,
//! and ORMs/clients send some of them (`ALTER SEQUENCE .. OWNED BY` from `pg_dump`-style schemas,
//! `REFRESH MATERIALIZED VIEW`, `CHECKPOINT`, `SET CONSTRAINTS ALL DEFERRED`), so `parse()` first
//! looks at the leading keywords of every statement chunk and routes these to `parse_extra`,
//! which hand-parses them with `sqlparser::parser::Parser`'s public token helpers.
//!
//! Only statements PGArbor will (eventually) bind get a typed variant. Recognized PostgreSQL
//! commands PGArbor deliberately does not implement (`CREATE RULE`, `CREATE CAST`, `ALTER DEFAULT
//! PRIVILEGES`, `SECURITY LABEL`, `CREATE TABLESPACE`, `ALTER SYSTEM`, `CREATE EVENT TRIGGER`,
//! `CREATE FOREIGN TABLE`, `CREATE PUBLICATION`, `CREATE SUBSCRIPTION`, `CREATE STATISTICS`,
//! `CREATE TRANSFORM`, `IMPORT FOREIGN SCHEMA`,
//! `CREATE USER MAPPING`, `CREATE AGGREGATE`, `CREATE CONVERSION`,
//! `SECURITY LABEL`, `LOAD`,
//! `START`-less `DECLARE`...) become [`ExtraStatement::Unsupported`] so the binder reports 0A000
//! instead of a bogus 42601.
use sqlparser::ast::{DataType, Expr, Ident, ObjectName, OperateFunctionArg};
use sqlparser::tokenizer::Span;

use crate::ir::stmt::{Overriding, TransactionStmt};
use pgarbor_catalog::ddl::tablespace::MovedKind;
use crate::parser::Parsed;

/// The `ON <kind>` target of `ALTER DEFAULT PRIVILEGES` (gram.y `defacl_privilege_target`).
/// `ROUTINES` is an alias of `FUNCTIONS` and maps to [`DefaultAclObject::Functions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultAclObject {
    Tables,
    Sequences,
    Functions,
    Types,
    Schemas,
    LargeObjects,
}

/// `ALTER DEFAULT PRIVILEGES` (gram.y `AlterDefaultPrivilegesStmt`). `for_roles` and `schemas` are
/// empty when the clause is absent. `privileges` is `None` for `ALL [PRIVILEGES]`, otherwise the
/// written privilege names (unquoted names keep their source spelling). `has_column_list` is true
/// when any privilege carries a `(column, ...)` list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlterDefaultPrivileges {
    pub for_roles: Vec<Ident>,
    pub schemas: Vec<Ident>,
    pub is_grant: bool,
    pub grant_option_for: bool,
    pub privileges: Option<Vec<Ident>>,
    pub has_column_list: bool,
    pub object: DefaultAclObject,
    pub grantees: Vec<Ident>,
    pub with_grant_option: bool,
    pub cascade: bool,
}

/// `GRANT` or `REVOKE` of privileges `ON PARAMETER` (gram.y `GrantStmt` / `RevokeStmt` with
/// `PARAMETER parameter_name_list`). `privileges` and `has_column_list` are as in
/// [`AlterDefaultPrivileges`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterGrant {
    pub is_grant: bool,
    /// `WITH GRANT OPTION`, or `GRANT OPTION FOR` of a REVOKE.
    pub grant_option: bool,
    pub privileges: Option<Vec<Ident>>,
    pub has_column_list: bool,
    /// Parameter names, unquoted parts in lower case.
    pub parameters: Vec<String>,
    pub grantees: Vec<Ident>,
    pub granted_by: Option<Ident>,
    pub cascade: bool,
}

/// Which command an [`ExtraStatement::TransactionModes`] was written as.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnCommandKind {
    Begin,
    StartTransaction,
    SetTransaction,
    SetSessionCharacteristics,
}

/// One relation of `VACUUM` / `ANALYZE` (PG `VacuumRelation`): `[ONLY] name [*] [(column, ...)]`.
#[derive(Clone, Debug, PartialEq)]
pub struct MaintenanceTarget {
    pub table: ObjectName,
    pub only: bool,
    pub columns: Vec<Ident>,
}

/// One option of `VACUUM` / `ANALYZE` (PG `DefElem` in `VacuumStmt.options`). `name` is upper-cased.
/// `value` is the value as written (a boolean word, a number with its sign, or a string's contents);
/// `None` when the option has no value.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MaintenanceOption {
    pub name: String,
    pub value: Option<String>,
    /// 1-based character position of the option name (for 42601 errors).
    pub pos: Option<u32>,
}

/// One entry of a `VACUUM` / `ANALYZE` table list (PG `relation_expr` plus `opt_name_list`):
/// `[ONLY] name [*] [(column, ...)]` or `ONLY (name)`. `*` (include inheritance children) is the default
/// and is not recorded; `only` is kept because it decides which relations PG reports.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MaintenanceTable {
    pub name: ObjectName,
    pub only: bool,
    pub columns: Vec<Ident>,
}

/// Object kind named by `COMMENT ON FUNCTION`, `PROCEDURE` or `ROUTINE`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineKind {
    Function,
    Procedure,
    Routine,
}

/// What `REINDEX` targets.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReindexKind {
    Index,
    Table,
    Schema,
    Database,
    System,
}

/// One action of `ALTER SEQUENCE`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum AlterSequenceAction {
    /// `INCREMENT [BY] n`, `MINVALUE n | NO MINVALUE`, `MAXVALUE`, `START [WITH] n`, `RESTART [[WITH] n]`,
    /// `CACHE n`, `[NO] CYCLE`, `AS type`, `OWNED BY ...`, in written order. Numeric option values
    /// keep their text (`-5`, `9223372036854775807`) so the binder range-checks them as PG does.
    Options(Vec<SequenceOptionAst>),
    /// `SET { LOGGED | UNLOGGED }`.
    SetLogged(bool),
    /// `RENAME TO new`.
    RenameTo(Ident),
    /// `OWNER TO role` (role may be `CURRENT_USER`/`SESSION_USER` keywords kept as idents).
    OwnerTo(Ident),
    /// `SET SCHEMA schema`.
    SetSchema(Ident),
}

/// One `ALTER SEQUENCE` option.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum SequenceOptionAst {
    As(sqlparser::ast::DataType),
    IncrementBy(String),
    MinValue(Option<String>),
    MaxValue(Option<String>),
    StartWith(String),
    /// `RESTART` (None) / `RESTART WITH n` (Some).
    Restart(Option<String>),
    Cache(String),
    Cycle(bool),
    /// `OWNED BY NONE` = None; `OWNED BY t.c` = Some(name parts).
    OwnedBy(Option<ObjectName>),
    /// `LOGGED` (true) / `UNLOGGED` (false) inside a CREATE SEQUENCE option list. PG's grammar
    /// accepts them there and `init_params` rejects them (XX000 `option "logged" not recognized`).
    /// ALTER SEQUENCE never produces this variant (it reports 0A000 at parse time).
    Logged(bool),
    /// `SEQUENCE NAME n`: legal grammar, rejected for CREATE SEQUENCE (42601 `invalid sequence option
    /// SEQUENCE NAME`). Only produced for CREATE SEQUENCE.
    SequenceName,
}

/// `CREATE ROLE`, `CREATE USER` or `CREATE GROUP`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleStmtKind {
    Role,
    /// Implies `LOGIN` unless the options say otherwise.
    User,
    /// Same as `Role`.
    Group,
}

/// One role option (PG `CreateOptRoleElem` / `AlterOptRoleElem`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum RoleOptionAst {
    /// `[ENCRYPTED] PASSWORD 'x'` (`Some`) or `PASSWORD NULL` (`None`).
    Password(Option<String>),
    Superuser(bool),
    Inherit(bool),
    CreateRole(bool),
    CreateDb(bool),
    Login(bool),
    Replication(bool),
    BypassRls(bool),
    /// `CONNECTION LIMIT n`; the sign is folded in. Range checking (`< -1`) is the binder's.
    ConnectionLimit(i32),
    /// `VALID UNTIL 'timestamp'` (the text; the binder parses it).
    ValidUntil(String),
    /// `ROLE r, ...` or `USER r, ...` (same PG defname `rolemembers`).
    RoleMembers(Vec<Ident>),
    /// `IN ROLE r, ...` or `IN GROUP r, ...` (CREATE only).
    AddRoleTo(Vec<Ident>),
    /// `ADMIN r, ...` (CREATE only).
    AdminMembers(Vec<Ident>),
    /// `SYSID n` (CREATE only, ignored by PG with a NOTICE).
    Sysid,
}

/// A role option with the 1-based character position of its first token (for 42601 conflicts).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct RoleOptionItem {
    pub option: RoleOptionAst,
    pub pos: Option<u32>,
}

/// One action of `ALTER DOMAIN name ...`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum AlterDomainAction {
    SetDefault(sqlparser::ast::Expr),
    DropDefault,
    SetNotNull,
    /// `ADD [CONSTRAINT name] NOT NULL`.
    AddNotNull { name: Option<Ident> },
    DropNotNull,
    /// `ADD [CONSTRAINT n] CHECK (expr) [NOT VALID]`.
    AddCheck { name: Option<Ident>, expr: sqlparser::ast::Expr, not_valid: bool },
    DropConstraint { name: Ident, if_exists: bool, cascade: bool },
    RenameConstraint { old: Ident, new: Ident },
    ValidateConstraint(Ident),
    RenameTo(Ident),
    OwnerTo(Ident),
    SetSchema(Ident),
}

/// The action of `ALTER TABLESPACE name ...`. Options are `name[=value]` strings.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterTablespaceAction {
    RenameTo(Ident),
    OwnerTo(Ident),
    SetOptions(Vec<String>),
    ResetOptions(Vec<String>),
}

/// One action of `ALTER DATABASE name ...`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum AlterDatabaseAction {
    RenameTo(Ident),
    OwnerTo(Ident),
    /// `[WITH] option...`: the options of `CREATE DATABASE`; the binder rejects those it cannot change.
    Options(Vec<DatabaseOption>),
    /// `SET ...` or `RESET ...`: a setting stored with the database.
    Setting(RoutineSetting),
    /// `REFRESH COLLATION VERSION`.
    RefreshCollationVersion,
    /// `SET TABLESPACE name`: moves the database; parsed so its syntax and transaction checks run first.
    SetTablespace(Ident),
}

/// `COPY` (see `parser_copy`).
#[derive(Clone, Debug, PartialEq)]
pub struct CopyStmt {
    pub source: CopySourceAst,
    pub is_from: bool,
    pub target: CopyTargetAst,
    /// Options in source order; the legacy spellings are reduced to the same names.
    pub options: Vec<CopyOptionAst>,
    /// `COPY ... FROM ... WHERE cond`.
    pub where_: Option<sqlparser::ast::Expr>,
}

/// What COPY reads or writes.
#[derive(Clone, Debug, PartialEq)]
pub enum CopySourceAst {
    Table { name: ObjectName, columns: Vec<Ident> },
    /// `COPY (query) TO`; the statement may be a query, INSERT, UPDATE, DELETE or MERGE.
    Query {
        statement: Box<sqlparser::ast::Statement>,
        overriding: Option<crate::ir::stmt::Overriding>,
        cte_overriding: crate::parser::CteOverriding,
        table_layout: Option<Box<crate::table_layout::TableLayout>>,
    },
}

/// The other side of COPY. The direction decides which of STDIN and STDOUT the pipe is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyTargetAst {
    Pipe,
    File(String),
    Program(String),
}

/// One COPY option (PG `DefElem`) with the position of its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOptionAst {
    pub name: String,
    pub arg: Option<CopyArg>,
    pub pos: Option<u32>,
}

/// Value of a COPY option.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyArg {
    /// A word (case-folded) or a string constant.
    Text(String),
    /// A numeric constant with its sign.
    Number(String),
    Star,
    /// A parenthesized list, or the column list of a legacy FORCE option.
    List(Vec<String>),
}

/// The action of a large-object statement.
#[derive(Clone, Debug, PartialEq)]
pub enum LargeObjectAction {
    Comment(Option<String>),
    OwnerTo(Ident),
}

/// One option of CREATE DATABASE as written (PG `createdb_opt_item`).
#[derive(Clone, Debug, PartialEq)]
pub struct DatabaseOption {
    pub name: String,
    pub value: DatabaseOptionValue,
    /// 1-based character position of the option.
    pub pos: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DatabaseOptionValue {
    Default,
    Integer(i64),
    /// A string, a word or a number that is not an integer.
    Text(String),
}


/// A role in `GRANT role TO ..` or `REVOKE role FROM ..`, written where the other forms have a privilege.
#[derive(Clone, Debug, PartialEq)]
pub struct GrantedRole {
    pub name: Ident,
    /// A column list follows the name, which only privileges can have.
    pub columns: bool,
}

/// Statements parsed by `parser_extra`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ExtraStatement {
    /// `DROP DATABASE [IF EXISTS] name [[WITH] (FORCE, ...)]`.
    DropDatabase { name: Ident, if_exists: bool, force: bool },
    /// `CREATE TABLESPACE name [OWNER role] LOCATION 'directory' [WITH (option = value, ...)]`.
    CreateTablespace { name: Ident, owner: Option<Ident>, location: String, options: Vec<String> },
    DropTablespace { name: Ident, if_exists: bool },
    AlterTablespace { name: Ident, action: AlterTablespaceAction },
    /// `COPY`.
    Copy(Box<CopyStmt>),
    /// Extensibility statements (operators, aggregates, operator classes/families, casts,
    /// conversions, collations, extensions, COMMENT ON those): amendment pgarbor-sql-rewrite-rls-merge.
    Ext(crate::ext_stmt::ExtStmt),
    /// Trigger and event-trigger statements (amendment triggers-01).
    Trigger(crate::trigger_stmt::TriggerStmt),
    /// `CREATE | ALTER | DROP | COMMENT ON` RULE.
    Rule(Box<crate::rule_syntax::RuleSyntax>),
    /// `CREATE TABLE name [(cols)] AS EXECUTE prepared [(args)] [WITH [NO] DATA]`. `create` is the
    /// CREATE TABLE AS with a placeholder query in place of `execute`.
    CreateTableAsExecute { create: Box<sqlparser::ast::Statement>, execute: Box<sqlparser::ast::Statement>, explain: Option<Box<sqlparser::ast::Statement>> },
    /// `REFRESH MATERIALIZED VIEW [CONCURRENTLY] name [WITH [NO] DATA]`.
    RefreshMaterializedView { name: ObjectName, concurrently: bool, with_data: bool },
    /// `REINDEX [(options)] {INDEX|TABLE|SCHEMA|DATABASE|SYSTEM} [CONCURRENTLY] [name]`. `options` is the
    /// parenthesized list as written (names upper-cased); the binder checks and interprets it.
    Reindex { kind: ReindexKind, options: Vec<MaintenanceOption>, name: Option<ObjectName>, concurrently: bool },
    /// `CLUSTER [VERBOSE] [table [USING index]]`.
    Cluster { table: Option<ObjectName>, index: Option<Ident>, verbose: bool },
    /// `CHECKPOINT`.
    Checkpoint,
    /// `PREPARE TRANSACTION`, `COMMIT PREPARED` and `ROLLBACK PREPARED`.
    TwoPhase(TransactionStmt),
    /// Every form of `VACUUM` (`vacuum` true) and `ANALYZE`. Legacy keywords become options without a
    /// value, as PG's grammar does. No targets = every table.
    Maintenance { vacuum: bool, options: Vec<MaintenanceOption>, targets: Vec<MaintenanceTarget> },
    /// `COMMENT ON {FUNCTION|PROCEDURE|ROUTINE} name [(argument list)] IS {'text' | NULL}`. `args` is
    /// `None` when the argument list was omitted; argument modes and names are kept (the binder ignores
    /// them for identity).
    CommentRoutine { kind: RoutineKind, name: ObjectName, args: Option<Vec<OperateFunctionArg>>, comment: Option<String> },
    /// `COMMENT ON CONSTRAINT name ON table IS ...` (`domain` for `ON DOMAIN`, which is not supported).
    CommentConstraint { name: Ident, table: ObjectName, domain: bool, comment: Option<String> },
    /// `ALTER LARGE OBJECT oid OWNER TO role` / `COMMENT ON LARGE OBJECT oid IS ...`. `oid` is the
    /// numeric constant as written.
    LargeObject { oid: String, action: LargeObjectAction },
    /// `SET CONSTRAINTS { ALL | name, ... } { DEFERRED | IMMEDIATE }` (`names` None = ALL).
    SetConstraints { names: Option<Vec<ObjectName>>, deferred: bool },
    /// `BEGIN` / `START TRANSACTION` / `SET TRANSACTION` / `SET SESSION CHARACTERISTICS AS TRANSACTION`
    /// with at least one `[NOT] DEFERRABLE` mode, which sqlparser's transaction modes cannot hold.
    /// Later modes override earlier ones, as in PG.
    TransactionModes {
        kind: TxnCommandKind,
        isolation: Option<crate::ir::IsolationLevel>,
        read_only: Option<bool>,
        deferrable: Option<bool>,
    },
    /// `DO [LANGUAGE lang] 'code'` (code = the string literal contents, dollar-quotes removed).
    Do { language: Option<Ident>, code: String },
    /// `CREATE [TEMP|TEMPORARY|UNLOGGED] SEQUENCE [IF NOT EXISTS] name [options in any order]`.
    CreateSequence { temporary: bool, unlogged: bool, if_not_exists: bool, name: ObjectName, options: Vec<SequenceOptionAst> },
    /// `CREATE {ROLE|USER|GROUP} name [WITH] [options in any order]`.
    CreateRole { kind: RoleStmtKind, name: Ident, options: Vec<RoleOptionItem> },
    /// `ALTER {ROLE|USER} name [WITH] [options in any order]` (RENAME stays with sqlparser).
    /// `ALTER GROUP g ADD | DROP USER m, ...` is the `RoleMembers` option; `drop_members` tells them apart.
    AlterRole { name: Ident, options: Vec<RoleOptionItem>, drop_members: bool },
    /// `ALTER GROUP g RENAME TO name`.
    RenameGroup { name: Ident, new_name: Ident },
    /// `ALTER {ROLE|USER} {name | ALL} [IN DATABASE d] {SET ... | RESET ...}`.
    AlterRoleSetting { name: Ident, database: Option<Ident>, change: RoutineSetting },
    /// `ALTER SEQUENCE [IF EXISTS] name action`.
    AlterSequence { if_exists: bool, name: ObjectName, action: AlterSequenceAction },
    /// `ALTER DOMAIN name action`.
    AlterDomain { name: ObjectName, action: AlterDomainAction },
    /// `CREATE DATABASE name [WITH] option ...`; `None` values are `DEFAULT`.
    CreateDatabase { name: Ident, options: Vec<DatabaseOption> },
    /// `ALTER DATABASE name action`.
    AlterDatabase { name: Ident, action: AlterDatabaseAction },
    /// `DROP OWNED BY role, ... [CASCADE|RESTRICT]`.
    DropOwned { roles: Vec<Ident>, cascade: bool },
    /// `REASSIGN OWNED BY old, ... TO new`.
    ReassignOwned { old_roles: Vec<Ident>, new_role: Ident },
    /// `ALTER MATERIALIZED VIEW [IF EXISTS] name RENAME TO new` / `SET SCHEMA` / `OWNER TO` (the only
    /// forms bound in v1); other actions are `Unsupported`.
    AlterMaterializedView { if_exists: bool, name: ObjectName, action: AlterMatViewAction },
    /// `ALTER MATERIALIZED VIEW [IF EXISTS] name cmd [, cmd ...]` for the subcommands that are not a
    /// single standalone action (storage parameters, column attributes, CLUSTER). All commands apply
    /// together or not at all (PG runs one `ATController` pass per statement).
    AlterMaterializedViewCmds { if_exists: bool, name: ObjectName, cmds: Vec<MatViewCmd> },
    /// `ALTER INDEX [IF EXISTS] name action [, action ...]` for the storage-parameter and tablespace
    /// subcommands (`SET (..)`, `RESET (..)`, `SET TABLESPACE`). `RENAME TO` stays with sqlparser.
    AlterIndex { if_exists: bool, name: ObjectName, actions: Vec<RelOptionAction> },
    /// `ALTER INDEX [IF EXISTS] name ALTER COLUMN column SET (..)` (`set`) or `RESET (..)`: PG refuses
    /// these for every index (`AT_SetOptions` / `AT_ResetOptions`, SQLSTATE 42809).
    AlterIndexColumnOptions { if_exists: bool, name: ObjectName, set: bool },
    /// `ALTER INDEX [IF EXISTS] i ALTER [COLUMN] c SET STATISTICS n`; -1 is `DEFAULT`.
    AlterIndexColumnStatistics {
        if_exists: bool,
        name: ObjectName,
        column: pgarbor_catalog::ddl::spec::IndexColumnSpec,
        target: i32,
    },
    /// `ALTER INDEX ALL IN TABLESPACE from SET TABLESPACE to [NOWAIT]`.
    AlterAllInTablespace { kind: MovedKind, from: Ident, owners: Vec<Ident>, to: Ident, nowait: bool },
    /// `ALTER INDEX IF EXISTS name RENAME TO new` (the form without `IF EXISTS` stays with sqlparser).
    AlterIndexRename { if_exists: bool, name: ObjectName, new_name: Ident },
    /// `ALTER TABLE [IF EXISTS] [ONLY] name ATTACH PARTITION partition {FOR VALUES ... | DEFAULT}`.
    AttachPartition { if_exists: bool, name: ObjectName, partition: ObjectName, for_values: Box<sqlparser::ast::ForValues> },
    /// `ALTER INDEX name ATTACH PARTITION partition`.
    AttachIndexPartition { name: ObjectName, partition: ObjectName },
    /// `ALTER VIEW [IF EXISTS] name action [, action ...]` with `SET (..)` / `RESET (..)`.
    AlterView { if_exists: bool, name: ObjectName, actions: Vec<RelOptionAction> },
    /// `ALTER VIEW [IF EXISTS] name ALTER [COLUMN] c SET DEFAULT e | DROP DEFAULT` (PG `AT_ColumnDefault`
    /// on a view; `default` is `None` for DROP DEFAULT). sqlparser 0.63 parses only `ALTER VIEW .. AS`.
    AlterViewColumnDefault { if_exists: bool, name: ObjectName, column: Ident, default: Option<sqlparser::ast::Expr> },
    /// `ALTER TYPE name SET SCHEMA new` (`RENAME TO` stays with sqlparser).
    AlterTypeSetSchema { name: ObjectName, schema: Ident },
    /// `GRANT role, ... TO member, ... [WITH {ADMIN|INHERIT|SET} {OPTION|TRUE|FALSE}, ...] [GRANTED BY r]`
    /// (gram.y `GrantRoleStmt`). `options` keep the written option name and its boolean value.
    GrantRole { roles: Vec<GrantedRole>, grantees: Vec<Ident>, options: Vec<(Ident, bool)>, grantor: Option<Ident> },
    /// `REVOKE [{ADMIN|INHERIT|SET} OPTION FOR] role, ... FROM member, ... [GRANTED BY r] [CASCADE|RESTRICT]`
    /// (gram.y `RevokeRoleStmt`); `option_for` is the written option name.
    RevokeRole { option_for: Option<Ident>, roles: Vec<GrantedRole>, grantees: Vec<Ident>, grantor: Option<Ident>, cascade: bool },
    /// `ALTER DEFAULT PRIVILEGES [FOR {ROLE|USER} r, ...] [IN SCHEMA s, ...] {GRANT ... | REVOKE [GRANT
    /// OPTION FOR] ...}` (gram.y `AlterDefaultPrivilegesStmt`). Bound by `binder::ddl_grant`, which
    /// validates it like PG and then reports 0A000 (default ACL storage is not implemented).
    AlterDefaultPrivileges(AlterDefaultPrivileges),
    /// `GRANT .. ON PARAMETER ..` and `REVOKE .. ON PARAMETER ..`.
    ParameterGrant(ParameterGrant),
    /// `ALTER TABLE [IF EXISTS] [ONLY] name RESET (..) [, SET (..) | RESET (..) ...]` (sqlparser has no
    /// `RESET` ALTER TABLE action).
    AlterTableOptions { if_exists: bool, name: ObjectName, actions: Vec<RelOptionAction> },
    /// `ALTER TABLE [IF EXISTS] [ONLY] name CLUSTER ON index` / `SET WITHOUT CLUSTER` (`index` is `None`).
    AlterTableCluster { if_exists: bool, name: ObjectName, index: Option<Ident> },
    /// `ALTER TABLE [IF EXISTS] [ONLY] name [NO] INHERIT parent`.
    AlterTableInherit { if_exists: bool, name: ObjectName, parent: ObjectName, inherit: bool },
    /// `ALTER TABLE [IF EXISTS] [ONLY] name OF type` (`Some`) / `NOT OF`.
    AlterTableOf { if_exists: bool, name: ObjectName, of_type: Option<ObjectName> },
    /// `ALTER TABLE [IF EXISTS] [ONLY] name DETACH PARTITION partition`.
    DetachPartition { if_exists: bool, name: ObjectName, partition: ObjectName, mode: crate::ir::DetachMode },
    /// `ALTER TABLE [IF EXISTS] [ONLY] name SET SCHEMA new`.
    AlterTableSetSchema { if_exists: bool, name: ObjectName, schema: Ident },
    /// `ALTER TYPE name OWNER TO role` (role may be a `CURRENT_USER`/`SESSION_USER`/`CURRENT_ROLE` ident).
    AlterTypeOwner { name: ObjectName, role: Ident },
    /// `ALTER VIEW [IF EXISTS] name RENAME TO new` / `RENAME [COLUMN] old TO new` (only the
    /// `RenameTo` and `RenameColumn` actions are produced).
    AlterViewRename { if_exists: bool, name: ObjectName, action: AlterMatViewAction },
    /// `ALTER TYPE name RENAME ATTRIBUTE old TO new [CASCADE | RESTRICT]` (composite types).
    AlterTypeRenameAttribute { name: ObjectName, old: Ident, new: Ident, cascade: bool },
    /// `ALTER VIEW [IF EXISTS] name OWNER TO role`.
    AlterViewOwner { if_exists: bool, name: ObjectName, role: Ident },
    /// `CREATE [OR REPLACE] FUNCTION | PROCEDURE` (gram.y `CreateFunctionStmt`).
    CreateRoutine(Box<CreateRoutine>),
    /// `ALTER FUNCTION | PROCEDURE | ROUTINE` (gram.y `AlterFunctionStmt` and the rename, owner, schema and
    /// extension-dependency forms for these object types).
    AlterRoutine(Box<AlterRoutine>),
    /// A PostgreSQL command PGArbor recognizes but does not implement: reported as 0A000
    /// `<feature> is not supported by PGArbor yet`. Examples of `feature`: `CREATE RULE`,
    /// `CREATE CAST`, `ALTER SYSTEM`, `SECURITY LABEL`.
    Unsupported { feature: String },
    /// `ALTER SYSTEM`, followed by a `SET` or `RESET` statement.
    AlterSystem(Box<sqlparser::ast::Statement>),
}

/// Supported `ALTER MATERIALIZED VIEW` actions.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum AlterMatViewAction {
    RenameTo(Ident),
    SetSchema(Ident),
    OwnerTo(Ident),
    /// `RENAME [COLUMN] old TO new`.
    RenameColumn { old: Ident, new: Ident },
}

/// One subcommand of a comma-separated `ALTER MATERIALIZED VIEW` list (PG `alter_table_cmd` forms that
/// apply to a materialized view). Standalone forms (`RENAME`, `SET SCHEMA`, `OWNER TO`) reach the
/// binder as [`AlterMatViewAction`] instead.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum MatViewCmd {
    /// `SET (name [= value], ...)` / `RESET (name, ...)` storage parameters of the relation.
    Options(RelOptionAction),
    /// `ALTER [COLUMN] c SET STATISTICS n | SET STORAGE s | SET COMPRESSION m | SET (..) | RESET (..)`.
    Column { column: Ident, action: ColumnAttrAction },
    /// `CLUSTER ON index` (`Some`) / `SET WITHOUT CLUSTER` (`None`).
    ClusterOn(Option<Ident>),
    /// `SET ACCESS METHOD name` (`Some`) / `SET ACCESS METHOD DEFAULT` (`None`).
    AccessMethod(Option<Ident>),
    Tablespace(Ident),
}

/// The column-level subcommands of `ALTER MATERIALIZED VIEW ... ALTER [COLUMN] c` (PG `AT_SetStatistics`,
/// `AT_SetStorage`, `AT_SetCompression`, `AT_SetOptions`, `AT_ResetOptions`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnAttrAction {
    /// `SET STATISTICS n` (signed, as PG `SignedIconst`; the range is checked by the catalog).
    Statistics(i32),
    /// `SET STORAGE name` (`plain`, `external`, `extended`, `main`; checked by the binder).
    Storage(Ident),
    /// `SET COMPRESSION name` (`pglz`, `lz4`, `default`; checked by the binder).
    Compression(Ident),
    /// `SET (name = value, ...)` on the column (attribute options, as `name=value` strings).
    Options(Vec<String>),
    /// `RESET (name, ...)` on the column.
    ResetOptions(Vec<String>),
}

/// One subcommand of `ALTER INDEX` / `ALTER VIEW` (PG `alter_table_cmds` subset), in source order.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum RelOptionAction {
    /// `SET (name [= value], ...)` as `name=value` strings; a bare name is kept as `name` (PG reads
    /// it as the boolean `true`). Values follow PG `def_arg`: strings as written, numbers with sign,
    /// unquoted words case-folded.
    SetOptions(Vec<String>),
    /// `RESET (name, ...)`.
    ResetOptions(Vec<String>),
    /// `SET TABLESPACE name` (indexes only).
    SetTablespace(Ident),
}

// ---------------------------------------------------------------------------------------------
// Routines (amendment pgarbor-sql-routine-statements)
// ---------------------------------------------------------------------------------------------

/// Written parameter mode (gram.y `arg_class`). `Default` is no mode at all, which reads as `IN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineParamMode {
    Default,
    In,
    Out,
    InOut,
    Variadic,
}

/// One `func_arg_with_default`, or one column of `RETURNS TABLE (..)`.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineParam {
    pub name: Option<Ident>,
    pub mode: RoutineParamMode,
    pub data_type: DataType,
    /// Written `SETOF type` (accepted by the grammar, rejected by the binder).
    pub setof: bool,
    pub default: Option<Expr>,
    /// Position of the first token of the parameter.
    pub pos: Option<u32>,
    pub type_pos: Option<u32>,
}

/// `RETURNS ..` of `CREATE FUNCTION`.
#[derive(Clone, Debug, PartialEq)]
pub enum RoutineReturns {
    Type { data_type: DataType, setof: bool },
    Table(Vec<RoutineParam>),
}

/// A string constant of `AS`, with the source span of the literal (positions inside the body).
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineString {
    pub value: String,
    pub span: Span,
}

/// One item of the attribute list (gram.y `createfunc_opt_item`), in source order.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineOption {
    pub kind: RoutineOptionKind,
    pub pos: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RoutineOptionKind {
    /// `AS 'definition'` or `AS 'obj_file', 'link_symbol'`.
    As(RoutineString, Option<RoutineString>),
    Language(Ident),
    /// `TRANSFORM FOR TYPE t, ...`.
    Transform(Vec<DataType>),
    Window,
    /// `IMMUTABLE`, `STABLE` or `VOLATILE`.
    Volatility(pgarbor_catalog::model::FuncVolatility),
    /// `STRICT` / `RETURNS NULL ON NULL INPUT` (true), `CALLED ON NULL INPUT` (false).
    Strict(bool),
    SecurityDefiner(bool),
    Leakproof(bool),
    /// The number as written, sign included.
    Cost(String),
    Rows(String),
    Support(ObjectName),
    /// The word as an identifier; only SAFE, RESTRICTED and UNSAFE are valid.
    Parallel(Ident),
    Set(RoutineSetting),
}

/// `SET ..` / `RESET ..` in a routine's attribute list (gram.y `FunctionSetResetClause`). Names are
/// folded; values are the texts of the value list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutineSetting {
    Set { name: String, values: Vec<String> },
    /// `SET TIME ZONE INTERVAL(p) '...'` where `p > MAX_INTERVAL_PRECISION` was clamped to 6.
    SetClampedInterval { name: String, values: Vec<String>, precision: i32 },
    FromCurrent { name: String },
    /// `RESET name` and `SET name TO DEFAULT`.
    Reset { name: String },
    ResetAll,
}

/// One statement of a SQL-standard routine body.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutineStmt {
    /// `RETURN expr`, parsed as `SELECT expr`.
    pub is_return: bool,
    pub parsed: Parsed,
    pub overriding: Option<Overriding>,
    /// The clause of the `INSERT`s that are CTE bodies.
    pub(crate) cte_overriding: crate::parser::CteOverriding,
    /// Side-table layout and exact-`Span` syntax markers for this statement.
    pub table_layout: Option<crate::table_layout::TableLayout>,
    /// Source text, and where it starts in the submitted string (bytes).
    pub text: String,
    pub byte_start: usize,
}

/// gram.y `opt_routine_body`.
#[derive(Clone, Debug, PartialEq)]
pub enum RoutineBody {
    /// `RETURN expr`.
    Return(Box<RoutineStmt>),
    /// `BEGIN ATOMIC stmt; ... END` (empty statements dropped).
    Atomic(Vec<RoutineStmt>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateRoutine {
    pub or_replace: bool,
    pub is_procedure: bool,
    pub name: ObjectName,
    pub params: Vec<RoutineParam>,
    pub returns: Option<RoutineReturns>,
    pub options: Vec<RoutineOption>,
    pub body: Option<RoutineBody>,
}

/// `ALTER FUNCTION | PROCEDURE | ROUTINE name [(args)] action`.
#[derive(Clone, Debug, PartialEq)]
pub struct AlterRoutine {
    pub kind: RoutineKind,
    pub name: ObjectName,
    /// `None` when no argument list was written.
    pub args: Option<Vec<RoutineParam>>,
    pub action: AlterRoutineAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlterRoutineAction {
    /// One or more attributes, with an optional meaningless `RESTRICT`.
    Options(Vec<RoutineOption>),
    RenameTo(Ident),
    OwnerTo(Ident),
    SetSchema(Ident),
    /// `[NO] DEPENDS ON EXTENSION name`.
    DependsOnExtension { extension: Ident, remove: bool },
}
