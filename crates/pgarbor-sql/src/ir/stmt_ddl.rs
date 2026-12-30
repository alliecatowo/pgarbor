use super::*;

// ---------------------------------------------------------------------------------------------
// ALTER
// ---------------------------------------------------------------------------------------------

/// The option of `DETACH PARTITION` (amendment pgarbor-sql-detach-mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachMode {
    Plain,
    Concurrently,
    Finalize,
}

/// One ALTER TABLE sub-command, in written order. Each variant maps to exactly one `CatalogTxn`
/// method (named in the variant docs). Sub-commands are bound sequentially against an evolving
/// in-memory copy of the relation (see `binder::ddl_alter`), so
/// `ADD COLUMN b int, ADD CHECK (b > 0)` binds the CHECK against the new column.
// CONTRACT
#[allow(clippy::large_enum_variant, reason = "Public CONTRACT enum AlterTableCmd; boxing variants would break downstream crates.")]
#[derive(Clone, Debug, PartialEq)]
pub enum AlterTableCmd {
    /// ATTACH PARTITION: `child` becomes the partition of the altered table described by `of`.
    AttachPartition { child: Oid, of: Box<pgarbor_catalog::ddl::spec::PartitionOfSpec> },
    /// ALTER INDEX ... ATTACH PARTITION: `index` becomes a partition of the altered index.
    AttachIndexPartition { index: Oid },
    /// `add_column(table, &spec, if_not_exists)`.
    AddColumn { spec: ColumnSpec, if_not_exists: bool },
    /// `drop_column(table, name, behavior, missing_ok)`.
    DropColumn { name: String, cascade: bool, missing_ok: bool },
    /// `rename_column(table, old, new, rewriter)`.
    RenameColumn { old: String, new: String },
    /// `alter_column_type(table, column, new_type, new_collation, new_ndims, new_default, needs_rewrite)`.
    /// `using` is the bound USING expression (or the implicit/assignment cast) the executor
    /// evaluates per row when `needs_rewrite`.
    AlterColumnType {
        column: String,
        new_type: TypeId,
        new_collation: Option<Oid>,
        new_ndims: i32,
        using: Option<BoundExpr>,
        new_default: Option<Option<StoredExpr>>,
        /// The own default of each inheritor that has one, converted to the new type.
        inheritor_defaults: Vec<(Oid, StoredExpr)>,
        needs_rewrite: bool,
    },
    /// `cmd` on `table`, a typed table that follows its composite type through ALTER ATTRIBUTE ... TYPE
    /// ... CASCADE. The other attribute changes need no command of their own.
    OnTypedTable { table: Oid, cmd: Box<AlterTableCmd> },
    /// `set_column_default(table, column, expr)` (`None` = DROP DEFAULT).
    SetDefault { column: String, expr: Option<StoredExpr> },
    /// `set_not_null`.
    SetNotNull { column: String },
    /// `drop_not_null`.
    DropNotNull { column: String },
    /// `add_identity`.
    AddIdentity { column: String, identity: IdentitySpec },
    /// `set_identity(table, column, kind, &options)`.
    SetIdentity { column: String, kind: Option<IdentityKind>, options: SequenceOptions },
    /// `drop_identity(table, column, missing_ok)`.
    DropIdentity { column: String, missing_ok: bool },
    /// `set_generation_expression`.
    SetExpression { column: String, expr: StoredExpr },
    /// `drop_expression(table, column, missing_ok)`.
    DropExpression { column: String, missing_ok: bool },
    /// `set_column_attribute`.
    SetColumnAttribute { column: String, attr: ColumnAttribute },
    /// `add_constraint(table, &spec)`.
    AddConstraint(ConstraintSpec),
    /// `drop_constraint(table, name, behavior, missing_ok)`.
    DropConstraint { name: String, cascade: bool, missing_ok: bool },
    /// `rename_constraint`.
    RenameConstraint { old: String, new: String },
    /// `validate_constraint`.
    ValidateConstraint { name: String },
    /// `alter_constraint(table, name, deferrable, initially_deferred, enforced, inherit)`.
    AlterConstraint { name: String, deferrable: Option<bool>, initially_deferred: Option<bool>, enforced: Option<bool>, inherit: Option<bool> },
    /// `set_relation_options(rel, set, reset)`.
    SetOptions { set: Vec<String>, reset: Vec<String> },
    /// `set_persistence`.
    SetLogged(bool),
    /// `set_access_method`; `None` is `DEFAULT` (`default_table_access_method`).
    SetAccessMethod(Option<String>),
    /// `alter_relation_tablespace`.
    SetTablespace(String),
    /// `set_replica_identity`.
    ReplicaIdentity(ReplicaIdentitySetting),
    /// `INHERIT parent` / `NO INHERIT parent`: `add_inherit` / `drop_inherit`.
    Inherit { parent: Oid, inherit: bool },
    /// `OF type` (the composite type) / `NOT OF`: `set_of_type`.
    OfType(Option<Oid>),
    /// `DETACH PARTITION`: `detach_partition(relation, partition)`.
    DetachPartition { partition: Oid, mode: DetachMode },
    /// `set_row_security(table, enable, force)`.
    RowSecurity { enable: Option<bool>, force: Option<bool> },
    /// `CLUSTER ON index` (`Some`) / `SET WITHOUT CLUSTER` (`None`): sets or clears `indisclustered`.
    ClusterOn { index: Option<Oid> },
    /// `ENABLE [REPLICA|ALWAYS] TRIGGER` / `DISABLE TRIGGER`: `set_trigger_enabled`.
    EnableTrigger { which: TriggerSelector, mode: TriggerEnabled },
    /// `ENABLE [REPLICA|ALWAYS] RULE name` / `DISABLE RULE name`: `set_rule_enabled` (PG `EnableDisableRule`).
    SetRuleEnabled { name: String, mode: TriggerEnabled },
    /// `apply_foreign_options(table, column, changes)`: foreign `OPTIONS` sub-command in a mixed `ALTER [FOREIGN] TABLE`.
    ForeignOptions { column: Option<String>, changes: Vec<pgarbor_catalog::ddl::foreign::OptionChange> },
}

/// `ALTER TABLE`/`VIEW`/`MATERIALIZED VIEW`/`TYPE (composite)` with a command list.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundAlterTable {
    pub relation: Oid,
    /// Which keyword was used (decides the error wording and the command tag).
    pub keyword: AlterRelKeyword,
    pub commands: Vec<AlterTableCmd>,
    /// `ALTER TABLE ONLY` (no recursion to inheritance children; amendment pgarbor-sql-06).
    pub only: bool,
}

/// One trigger statement over a resolved relation.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum TriggerCommand {
    Create(Box<TriggerSpec>),
    Rename { relation: Oid, name: String, new_name: String },
    Drop { relation: Oid, name: String, if_exists: bool, cascade: bool },
}

impl TriggerCommand {
    pub fn tag(&self) -> &'static str {
        match self {
            TriggerCommand::Create(_) => "CREATE TRIGGER",
            TriggerCommand::Rename { .. } => "ALTER TRIGGER",
            TriggerCommand::Drop { .. } => "DROP TRIGGER",
        }
    }
}

/// The object-kind word of an ALTER statement over a relation.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlterRelKeyword {
    Table,
    View,
    MaterializedView,
    Index,
    Sequence,
    ForeignTable,
    /// `ALTER TYPE composite ADD/DROP/ALTER ATTRIBUTE`.
    Type,
}

/// Every other ALTER (and ownership / schema / rename) action. One variant per `CatalogTxn`
/// method; the executor wraps each in one catalog statement.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum AlterAction {
    /// `rename_relation(rel, new_name, rewriter)` (table/view/matview/sequence/index/composite).
    RenameRelation { rel: Oid, new_name: String, keyword: AlterRelKeyword },
    /// `rename_index` is used instead for indexes when the executor needs constraint renames:
    /// the executor chooses by `keyword == Index`.
    /// `set_relation_schema(rel, new_schema, rewriter)`.
    SetRelationSchema { rel: Oid, new_schema: Oid, keyword: AlterRelKeyword },
    /// `alter_relation_owner(rel, new_owner)`.
    RelationOwner { rel: Oid, new_owner: Oid, keyword: AlterRelKeyword },
    /// `alter_index_options(index, set, reset)`.
    IndexOptions { index: Oid, set: Vec<String>, reset: Vec<String> },
    /// `ALTER INDEX ... ALTER COLUMN ... SET STATISTICS`.
    IndexStatistics { index: Oid, column: pgarbor_catalog::ddl::spec::IndexColumnSpec, target: i32 },
    /// `set_view_options(view, set, reset)`.
    ViewOptions { view: Oid, set: Vec<String>, reset: Vec<String> },
    /// `alter_sequence(seq, &options, owned_by)`.
    Sequence { sequence: Oid, options: SequenceOptions, owned_by: Option<Option<(Oid, i16)>> },
    /// `rename_schema(old, new)`.
    RenameSchema { old: String, new: String },
    /// `alter_schema_owner(name, new_owner)`.
    SchemaOwner { name: String, new_owner: Oid },
    /// `rename_type(ty, new_name, rewriter)` (enum, domain).
    RenameType { ty: Oid, new_name: String },
    /// `set_type_schema(ty, new_schema, rewriter)`: `ALTER TYPE ... SET SCHEMA` (enum, composite).
    SetTypeSchema { ty: Oid, new_schema: Oid },
    /// `set_type_schema(ty, new_schema, rewriter)` for `ALTER DOMAIN ... SET SCHEMA` (same effect,
    /// command tag `ALTER DOMAIN`).
    SetDomainSchema { ty: Oid, new_schema: Oid },
    /// `alter_type_owner(ty, new_owner)`.
    TypeOwner { ty: Oid, new_owner: Oid },
    /// `add_enum_value(ty, label, &position, if_not_exists)`.
    AddEnumValue { ty: Oid, label: String, position: EnumPosition, if_not_exists: bool },
    /// `rename_enum_value(ty, old, new)`.
    RenameEnumValue { ty: Oid, old: String, new: String },
    /// `alter_domain_default(domain, default)`.
    DomainDefault { domain: Oid, default: Option<StoredExpr> },
    /// `alter_domain_not_null(domain, set)`; the executor validates the returned columns.
    DomainNotNull { domain: Oid, set: bool, name: Option<String> },
    /// `add_domain_constraint(domain, &spec)`.
    AddDomainConstraint { domain: Oid, spec: DomainConstraintSpec },
    /// `drop_domain_constraint(domain, name, missing_ok, behavior)`.
    DropDomainConstraint { domain: Oid, name: String, missing_ok: bool, cascade: bool },
    /// `rename_domain_constraint(domain, old, new)`.
    RenameDomainConstraint { domain: Oid, old: String, new: String },
    /// `validate_domain_constraint(domain, name)`.
    ValidateDomainConstraint { domain: Oid, name: String },
    /// `alter_function_attrs(func, &changes)`.
    /// `config` holds the SET / RESET clauses; the executor adds their result to `changes`.
    FunctionAttrs { func: Oid, changes: FunctionChanges, config: Vec<ConfigChange> },
    /// `function_depends_on_extension(func, extension, remove)`: `[NO] DEPENDS ON EXTENSION`.
    FunctionExtension { func: Oid, extension: Oid, remove: bool },
    /// `rename_function(func, new_name, rewriter)`.
    RenameFunction { func: Oid, new_name: String },
    /// `set_function_schema(func, new_schema, rewriter)`.
    SetFunctionSchema { func: Oid, new_schema: Oid },
    /// `alter_function_owner(func, new_owner)`.
    FunctionOwner { func: Oid, new_owner: Oid },
    /// `alter_role(role, &changes)`.
    Role { role: Oid, changes: RoleChanges },
    /// `rename_role(role, new_name)`.
    RenameRole { role: Oid, new_name: String },
    /// `alter_role_setting`: `role` 0 = ALL. The executor resolves the change against the session settings.
    RoleConfig { role: Oid, database: Option<String>, change: ConfigChange },
    /// `rename_database(name, new_name)`.
    RenameDatabase { name: String, new_name: String },
    /// `alter_database_owner(name, new_owner)`.
    DatabaseOwner { name: String, new_owner: Oid },
    /// `set_database_config`, resolved like `RoleConfig`.
    DatabaseConfig { name: String, change: ConfigChange },
    /// `alter_database_options(name, allow_conn, conn_limit, is_template)`.
    DatabaseOptions { name: String, allow_conn: Option<bool>, conn_limit: Option<i32>, is_template: Option<bool> },
    /// `ALTER DATABASE name REFRESH COLLATION VERSION`.
    DatabaseRefreshCollation { name: String },
    /// `ALTER DATABASE name SET TABLESPACE tablespace`: the database is looked up and the move is checked
    /// by the executor after the transaction-block check.
    DatabaseTablespace { name: String, tablespace: String },
    /// `rename_tablespace(name, new_name)`.
    RenameTablespace { name: String, new_name: String },
    /// `alter_tablespace_options(name, set, reset)`.
    TablespaceOptions { name: String, set: Vec<String>, reset: Vec<String> },
    MoveAllInTablespace(MoveAllInTablespace),
    /// Generic `alter_owner(addr, new_owner)` for objects without a dedicated variant.
    Owner { addr: ObjectAddress, new_owner: Oid },
    /// Runs `inner` but reports `tag` as the command tag (`ALTER PROCEDURE`, `ALTER ROUTINE`, `ALTER AGGREGATE`, `ALTER DOMAIN`).
    Routine { tag: &'static str, inner: Box<AlterAction> },
}

/// `ALTER {TABLE | INDEX | MATERIALIZED VIEW} ALL IN TABLESPACE from [OWNED BY owners] SET TABLESPACE to [NOWAIT]`.
#[derive(Clone, Debug, PartialEq)]
pub struct MoveAllInTablespace {
    pub kind: MovedKind,
    pub from: String,
    /// Empty without `OWNED BY`.
    pub owners: Vec<Oid>,
    pub to: String,
    pub nowait: bool,
}

/// CREATE TABLESPACE.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCreateTablespace {
    pub name: String,
    pub owner: Option<String>,
    pub location: String,
    /// `name=value` strings.
    pub options: Vec<String>,
}

impl AlterAction {
    /// PG command tag (`ALTER TABLE`, `ALTER SEQUENCE`, `ALTER ROLE`, ...).
    pub fn tag(&self) -> &'static str {
        fn kw(k: &AlterRelKeyword) -> &'static str {
            match k {
                AlterRelKeyword::Table => "ALTER TABLE",
                AlterRelKeyword::View => "ALTER VIEW",
                AlterRelKeyword::MaterializedView => "ALTER MATERIALIZED VIEW",
                AlterRelKeyword::Index => "ALTER INDEX",
                AlterRelKeyword::Sequence => "ALTER SEQUENCE",
                AlterRelKeyword::ForeignTable => "ALTER FOREIGN TABLE",
                AlterRelKeyword::Type => "ALTER TYPE",
            }
        }
        match self {
            AlterAction::RenameRelation { keyword, .. }
            | AlterAction::SetRelationSchema { keyword, .. }
            | AlterAction::RelationOwner { keyword, .. } => kw(keyword),
            AlterAction::IndexOptions { .. } | AlterAction::IndexStatistics { .. } => "ALTER INDEX",
            AlterAction::ViewOptions { .. } => "ALTER VIEW",
            AlterAction::Sequence { .. } => "ALTER SEQUENCE",
            AlterAction::RenameSchema { .. } | AlterAction::SchemaOwner { .. } => "ALTER SCHEMA",
            AlterAction::RenameType { .. }
            | AlterAction::SetTypeSchema { .. }
            | AlterAction::TypeOwner { .. }
            | AlterAction::AddEnumValue { .. }
            | AlterAction::RenameEnumValue { .. } => "ALTER TYPE",
            AlterAction::DomainDefault { .. }
            | AlterAction::DomainNotNull { .. }
            | AlterAction::AddDomainConstraint { .. }
            | AlterAction::DropDomainConstraint { .. }
            | AlterAction::RenameDomainConstraint { .. }
            | AlterAction::ValidateDomainConstraint { .. }
            | AlterAction::SetDomainSchema { .. } => "ALTER DOMAIN",
            AlterAction::FunctionAttrs { .. }
            | AlterAction::RenameFunction { .. }
            | AlterAction::SetFunctionSchema { .. }
            | AlterAction::FunctionOwner { .. }
            | AlterAction::FunctionExtension { .. } => "ALTER FUNCTION",
            AlterAction::Role { .. } | AlterAction::RenameRole { .. } | AlterAction::RoleConfig { .. } => "ALTER ROLE",
            AlterAction::RenameDatabase { .. }
            | AlterAction::DatabaseOwner { .. }
            | AlterAction::DatabaseConfig { .. }
            | AlterAction::DatabaseOptions { .. }
            | AlterAction::DatabaseRefreshCollation { .. }
            | AlterAction::DatabaseTablespace { .. } => "ALTER DATABASE",
            AlterAction::RenameTablespace { .. } | AlterAction::TablespaceOptions { .. } => "ALTER TABLESPACE",
            AlterAction::MoveAllInTablespace(m) => match m.kind {
                MovedKind::Table => "ALTER TABLE",
                MovedKind::Index => "ALTER INDEX",
                MovedKind::MatView => "ALTER MATERIALIZED VIEW",
            },
            AlterAction::Owner { addr, .. } if addr.class == ObjClass::Tablespace => "ALTER TABLESPACE",
            AlterAction::Owner { .. } => "ALTER OWNER",
            AlterAction::Routine { tag, .. } => tag,
        }
    }
}

/// CREATE FUNCTION / PROCEDURE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCreateFunction {
    /// `oid` is 0; the catalog allocates it. `config` is empty: the executor fills it from `config` below.
    pub function: Function,
    pub or_replace: bool,
    /// `SET` clauses in written order (amendment pgarbor-sql-routine-statements).
    pub config: Vec<ConfigChange>,
    /// The user function that is the validator of the routine's language: called with the routine's OID
    /// once the routine exists. Builtin validators have already run in the binder.
    pub validator: Option<Oid>,
    /// The undefined return type, named as written: the executor creates its shell type first and puts that
    /// OID in `function.ret` (PG `compute_return_type`). `function.ret` is 0 until then.
    pub new_shell_return: Option<QName>,
}

/// One `SET` / `RESET` clause of a routine, or one stored for a role or a database. Applying it needs the session settings (current values,
/// canonical names, validation), so the executor turns the list into `proconfig` entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigChange {
    /// The items of the value list, not yet joined.
    Set { name: String, values: Vec<String> },
    FromCurrent { name: String },
    /// `RESET name` / `SET name TO DEFAULT`: drops an earlier entry.
    Reset { name: String },
    ResetAll,
}

/// DROP [IF EXISTS] kind names [CASCADE|RESTRICT] (`DropKind::Role` included).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundDrop {
    pub kind: DropKind,
    pub targets: Vec<DropTarget>,
    pub if_exists: bool,
    pub cascade: bool,
    /// `DROP INDEX CONCURRENTLY`; the session sets it (the binder never sees the keyword).
    pub concurrently: bool,
}

/// CREATE DATABASE (PGArbor databases are catalog rows; a single container hosts `postgres`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCreateDatabase {
    pub name: String,
    /// `OWNER` role name; `None` is the current user.
    pub owner: Option<String>,
    pub template: Option<String>,
    /// `pg_enc` number of a server encoding.
    pub encoding: Option<i32>,
    /// `LC_COLLATE`, or `LOCALE`.
    pub lc_collate: Option<String>,
    /// `LC_CTYPE`, or `LOCALE`.
    pub lc_ctype: Option<String>,
    /// `BUILTIN_LOCALE` or `ICU_LOCALE`, or `LOCALE`.
    pub locale: Option<String>,
    /// `BUILTIN_LOCALE` was given.
    pub is_builtin_locale: bool,
    /// `ICU_LOCALE` was given.
    pub is_icu_locale: bool,
    pub icu_rules: Option<String>,
    /// `pg_database.datlocprovider`.
    pub locale_provider: Option<u8>,
    pub collation_version: Option<String>,
    pub connection_limit: i32,
    pub is_template: bool,
    pub allow_connections: bool,
    pub tablespace: Option<String>,
    pub strategy: Option<String>,
    pub oid: Option<Oid>,
}

// ---------------------------------------------------------------------------------------------
// Utility statements
// ---------------------------------------------------------------------------------------------

/// Transaction isolation levels.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

/// Transaction characteristics (`None` = not specified).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxnModes {
    pub isolation: Option<IsolationLevel>,
    pub read_only: Option<bool>,
    pub deferrable: Option<bool>,
}

/// Transaction control.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionStmt {
    /// BEGIN / START TRANSACTION.
    Begin(TxnModes),
    /// COMMIT / END. `chain` = AND CHAIN.
    Commit { chain: bool },
    /// ROLLBACK / ABORT.
    Rollback { chain: bool },
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackToSavepoint(String),
    /// `SET TRANSACTION ...` (current transaction).
    SetTransaction(TxnModes),
    /// `SET TRANSACTION SNAPSHOT 'id'`.
    ImportSnapshot(String),
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION ...`.
    SetSessionCharacteristics(TxnModes),
    /// `PREPARE TRANSACTION 'gid'`.
    PrepareTransaction(String),
    /// `COMMIT PREPARED 'gid'`.
    CommitPrepared(String),
    /// `ROLLBACK PREPARED 'gid'`.
    RollbackPrepared(String),
}

/// `SET` scope.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetScope {
    Session,
    Local,
}

/// Value of a `SET`.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetValue {
    /// `SET x TO DEFAULT` (same as RESET).
    Default,
    /// `SET x FROM CURRENT`.
    FromCurrent,
    /// One or more values, each already rendered as PG renders a `SET` argument (identifier or
    /// string literal contents, numbers as written; `SET search_path = a, "B"` -> `["a","B"]`).
    Values(Vec<String>),
}

/// `SET [SESSION|LOCAL] name = value`. `name` is lower-cased; special forms are normalized:
/// `SET TIME ZONE x` -> `timezone`, `SET NAMES x` -> `client_encoding`, `SET SCHEMA 'x'` ->
/// `search_path`.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetStmt {
    pub scope: SetScope,
    pub name: String,
    pub value: SetValue,
}

/// `COPY` direction.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyDirection {
    From,
    To,
}

/// Where COPY data comes from / goes to.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CopyEndpoint {
    Stdin,
    Stdout,
    /// Server-side file (superuser / pg_read_server_files only).
    File(String),
    Program(String),
}

/// COPY format.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    Text,
    Csv,
    Binary,
}

/// COPY options with PG defaults resolved by the binder (`delimiter` tab for text, comma for CSV...).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOptions {
    pub format: CopyFormat,
    pub delimiter: char,
    pub null_string: String,
    pub header: bool,
    /// `HEADER MATCH`: COPY FROM checks the header line against the column names (`header` is set too).
    pub header_match: bool,
    pub quote: char,
    pub escape: char,
    pub force_quote_all: bool,
    pub force_quote: Vec<i16>,
    pub force_not_null: Vec<i16>,
    pub force_null: Vec<i16>,
    /// `convert_selectively` (PG `copy.c`, undocumented): COPY FROM converts only these columns; the
    /// fields of the others are ignored and the columns stay NULL. `None`: the option is absent.
    pub convert_selectively: Option<Vec<i16>>,
    pub encoding: Option<String>,
    pub freeze: bool,
    pub default_string: Option<String>,
    /// `ON_ERROR ignore`: COPY FROM skips rows whose input conversion fails.
    pub on_error_ignore: bool,
    pub log_verbosity: CopyLogVerbosity,
    /// `REJECT_LIMIT n`: fail once more than `n` rows were skipped.
    pub reject_limit: Option<i64>,
}

/// COPY `LOG_VERBOSITY`: which NOTICEs `ON_ERROR ignore` raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyLogVerbosity {
    /// None.
    Silent,
    /// A summary at the end.
    Default,
    /// One per skipped row, and the summary.
    Verbose,
}

/// COPY target: a table (with column list) or a plannable statement that returns rows (a query, or DML with
/// RETURNING).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum CopyTarget {
    Table { table: Box<TargetTable>, columns: Vec<i16> },
    Query(Box<BoundStatement>),
}

/// Bound COPY.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCopy {
    /// Original DML privileges preserved when a COPY query is rewritten by rules.
    pub requires: Vec<RulePrivilege>,
    pub direction: CopyDirection,
    pub target: CopyTarget,
    pub endpoint: CopyEndpoint,
    pub options: CopyOptions,
    /// `COPY FROM ... WHERE cond` over the target columns.
    pub where_: Option<BoundExpr>,
}
