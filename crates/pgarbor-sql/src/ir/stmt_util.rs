use super::*;

/// EXPLAIN output format.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainFormat {
    Text,
    Xml,
    Json,
    Yaml,
}

/// `SERIALIZE` output format: which wire representation EXPLAIN ANALYZE measures.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainSerialize {
    Text,
    Binary,
}

/// How the query of an explained `DECLARE` is planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorPlan {
    /// `SCROLL` was given: the plan must be able to go backwards.
    pub scroll: bool,
}

/// EXPLAIN options (PG defaults: COSTS on, others off).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExplainOptions {
    pub analyze: bool,
    pub verbose: bool,
    pub costs: bool,
    pub buffers: bool,
    /// What planning allocated.
    pub memory: bool,
    pub timing: bool,
    pub summary: bool,
    pub settings: bool,
    pub wal: bool,
    /// `None` is `SERIALIZE NONE`.
    pub serialize: Option<ExplainSerialize>,
    pub format: ExplainFormat,
    /// The first `$n` the explained statement mentions (number, position), unless GENERIC_PLAN was
    /// given: the session refuses it when no value was bound for it.
    pub unbound_param: Option<(u32, Option<u32>)>,
    /// The statement is `DECLARE CURSOR`; what is explained is its query.
    pub cursor: Option<CursorPlan>,
}

impl Default for ExplainOptions {
    fn default() -> ExplainOptions {
        ExplainOptions {
            unbound_param: None,
            cursor: None,
            analyze: false,
            verbose: false,
            costs: true,
            buffers: false,
            memory: false,
            timing: false,
            summary: false,
            settings: false,
            wal: false,
            serialize: None,
            format: ExplainFormat::Text,
        }
    }
}

/// EXPLAIN [options] statement.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundExplain {
    pub options: ExplainOptions,
    pub statement: Box<BoundStatement>,
    /// The error of the option list (amendment sqltext-2-explain-option-errors). PG checks the options when
    /// the statement runs (`ExplainQuery`), after the statement is analyzed, so it is raised by the executor.
    pub option_error: Option<PgError>,
}

/// PREPARE name [(types)] AS statement.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundPrepare {
    pub name: String,
    /// Parameter types after inference (declared types first, the rest inferred).
    pub param_types: Vec<TypeId>,
    pub statement: Box<BoundStatement>,
    /// As `BindOutput::depends_on_role`, for the inner statement.
    pub depends_on_role: bool,
    /// Source text of the inner statement (for `pg_prepared_statements.statement`).
    pub text: String,
    /// The whole submitted string, which `pg_prepared_statements.statement` shows.
    pub query_string: String,
}

/// EXECUTE name (args). Arguments are bound in an empty scope; the SESSION coerces them to the
/// prepared statement's parameter types with `binder::utility::coerce_execute_args`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundExecute {
    pub name: String,
    pub args: Vec<BoundExpr>,
    /// Source position of each argument (for errors raised while coercing/evaluating it).
    pub arg_positions: Vec<Option<u32>>,
}

/// `DISCARD {ALL|PLANS|SEQUENCES|TEMP}`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscardKind {
    All,
    Plans,
    Sequences,
    Temp,
}

/// Table lock modes.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockMode {
    AccessShare,
    RowShare,
    RowExclusive,
    ShareUpdateExclusive,
    Share,
    ShareRowExclusive,
    Exclusive,
    AccessExclusive,
}

/// LOCK TABLE.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundLock {
    pub tables: Vec<Oid>,
    /// The schema and name each of `tables` was written with: what they stand for is looked up again
    /// after a wait for a lock.
    pub names: Vec<(Option<String>, String)>,
    /// The named tables not written `ONLY`, and the tables the named views read with their children:
    /// their inheritance descendants are locked like them, without a privilege check of their own.
    pub recursive: Vec<Oid>,
    pub mode: LockMode,
    pub nowait: bool,
}

/// `SET CONSTRAINTS { ALL | names } { DEFERRED | IMMEDIATE }`. The executor looks the names up.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintsSet {
    /// `None` = `ALL`.
    pub names: Option<Vec<crate::names::QualName>>,
    pub deferred: bool,
}

/// `DO [LANGUAGE x] 'code'` (execution of procedural languages is later work).
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundDo {
    pub language: String,
    pub code: String,
}

/// `CALL proc(args)`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCall {
    pub procedure: Oid,
    pub name: String,
    pub args: Vec<BoundExpr>,
    /// The argument supplied for each OUT / INOUT parameter, in declared order, before coercion.
    /// PL/pgSQL assigns the results only to variables, so these are what it checks and targets.
    pub outputs: Vec<BoundExpr>,
    /// The row the call returns (one column per OUT / INOUT parameter, polymorphic types resolved);
    /// empty when the procedure has none.
    pub columns: Vec<OutputColumn>,
}

/// Maintenance commands PGArbor accepts without doing physical work.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceKind {
    Reindex,
    /// `REINDEX ... CONCURRENTLY`: copies of the indexes are built and then replace them. Forbidden inside a
    /// transaction block. `multiple`: of a schema or the database.
    ReindexConcurrently { multiple: bool },
    /// `REINDEX SCHEMA | DATABASE | SYSTEM`: like `Reindex`, but forbidden inside a transaction
    /// block under the given command name.
    ReindexMultiple(&'static str),
    /// `REINDEX SCHEMA` of a schema with nothing to rebuild: the same transaction-block rule, no work.
    /// `catalogs`: the schema holds system tables, which a concurrent REINDEX skips with one warning.
    ReindexEmptySchema { concurrently: bool, catalogs: bool },
    /// `REINDEX SCHEMA`, or `REINDEX DATABASE | SYSTEM` without `schema`, by a role that does not own it. The
    /// error is raised at execution, after the transaction-block check under the name `command`.
    ReindexNotOwner { schema: Option<Oid>, command: &'static str },
    Cluster { verbose: bool },
    Checkpoint,
}

/// Whether VACUUM removes the index entries of dead rows (PG `VacOptValue`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexCleanup {
    /// Unless there are few of them.
    Auto,
    On,
    Off,
}

/// `VACUUM` or `ANALYZE` with its options checked.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundVacuum {
    /// The command is VACUUM (else ANALYZE).
    pub vacuum: bool,
    /// Collect statistics (always for ANALYZE).
    pub analyze: bool,
    pub full: bool,
    pub skip_locked: bool,
    /// `VACUUM (ONLY_DATABASE_STATS)`: no table is processed.
    pub only_database_stats: bool,
    /// `VACUUM (FREEZE)`: freeze the rows of every finished transaction.
    pub freeze: bool,
    /// `VACUUM (SKIP_DATABASE_STATS)`: `datfrozenxid` stays as it is.
    pub skip_database_stats: bool,
    /// `PROCESS_MAIN` and `PROCESS_TOAST`: clean the table itself, its TOAST table.
    pub process_main: bool,
    pub process_toast: bool,
    /// `TRUNCATE`; `None` = as the table's `vacuum_truncate`, else the setting of that name, says.
    pub truncate: Option<bool>,
    /// `INDEX_CLEANUP`; `None` = as the table's `vacuum_index_cleanup` says, else automatic.
    pub index_cleanup: Option<IndexCleanup>,
    /// `PARALLEL n` worker count (0 when not given; PG `VacuumParams.nworkers`).
    pub parallel_workers: i64,
    /// `VERBOSE`: the current database name, which the `vacuuming` line of each table shows.
    pub verbose: Option<String>,
    /// Empty = every table the role may maintain.
    pub targets: Vec<VacuumTarget>,
}

/// One relation of the command, in written order.
#[derive(Clone, Debug, PartialEq)]
pub struct VacuumTarget {
    /// Any `pg_class` OID; the executor skips kinds it cannot process with a WARNING.
    pub relation: Oid,
    pub only: bool,
    pub columns: Vec<String>,
}

/// What a large-object DDL statement changes.
#[derive(Clone, Debug, PartialEq)]
pub enum LargeObjectChange {
    Comment(Option<String>),
    Owner(Oid),
}

/// `GRANT` / `REVOKE` of privileges on configuration parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundParameterGrant {
    /// Parameter names as written, unquoted parts in lower case.
    pub parameters: Vec<String>,
    pub revoke: bool,
    /// The grant to make on each parameter (its target is replaced), or what is wrong with the roles or
    /// privileges. PostgreSQL reports an unknown parameter first.
    pub spec: Result<GrantSpec>,
}

/// The statement variants.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum BoundStatement {
    /// Empty statement (`;`): EmptyQueryResponse.
    Empty,
    /// Accepted statement with no effect (e.g. `ALTER TABLE IF EXISTS missing ...`, `SET
    /// CONSTRAINTS`): only `tag` and `notices` are reported.
    Noop { tag: String, notices: Vec<PgError> },

    // --- queries and DML ---
    Query(Box<BoundQuery>),
    Insert(Box<BoundInsert>),
    Update(Box<BoundUpdate>),
    Delete(Box<BoundDelete>),
    /// MERGE (amendment pgarbor-sql-rewrite-rls-merge).
    Merge(Box<BoundMerge>),
    /// CREATE / ALTER / DROP POLICY (amendment pgarbor-sql-rewrite-rls-merge).
    Policy(Box<PolicyStmt>),
    /// CREATE / ALTER / DROP RULE.
    Rule(Box<RuleStmt>),
    /// A statement replaced by the rewrite rules of its target.
    Rewritten(Box<BoundRewritten>),
    CreateTableAs(Box<BoundCreateTableAs>),
    Truncate(BoundTruncate),

    // --- DDL ---
    /// `elements`: the schema elements in written order, bound by the executor one after another once the
    /// schema exists (`schema_elements::arrange`).
    CreateSchema { name: String, owner: Oid, if_not_exists: bool, elements: Vec<crate::parser::RawStatement> },
    CreateTable(Box<CreateTableSpec>),
    CreateIndex(Box<IndexSpec>),
    CreateView(Box<BoundCreateView>),
    CreateSequence(Box<CreateSequenceSpec>),
    CreateEnum(CreateEnumSpec),
    CreateDomain(Box<CreateDomainSpec>),
    CreateComposite(CreateCompositeSpec),
    CreateFunction(Box<BoundCreateFunction>),
    /// CREATE / ALTER / DROP TRIGGER and EVENT TRIGGER (amendment triggers-01).
    Trigger(TriggerCommand),
    CreateRole(Box<CreateRoleSpec>),
    CreateDatabase(Box<BoundCreateDatabase>),
    AlterTable(Box<BoundAlterTable>),
    Alter(Box<AlterAction>),
    Drop(Box<BoundDrop>),
    DropDatabase { name: String, if_exists: bool, force: bool },
    CreateTablespace(Box<BoundCreateTablespace>),
    DropTablespace { name: String, if_exists: bool },
    Comment { addr: ObjectAddress, text: Option<String> },
    /// `ALTER LARGE OBJECT` / `COMMENT ON LARGE OBJECT` (amendment pgarbor-large-objects).
    LargeObject { oid: Oid, change: LargeObjectChange },
    /// Extensibility DDL (operators, aggregates, operator classes/families, casts, conversions,
    /// collations, extensions): executed by `CatalogTxn::run_ext` (amendment pgarbor-sql-rewrite-rls-merge).
    Ext(Box<pgarbor_catalog::ddl::ext_spec::ExtDdl>),
    /// `GRANT privileges ON ...` / `REVOKE` (`revoke = true`). One spec per (object, ...) pair of the
    /// statement: `GRANT SELECT ON a, b TO x, y` is two specs (each listing both grantees).
    /// `objects`: the kind of object as the statement named it (PG `stringify_grant_objtype`).
    Grant { specs: Vec<GrantSpec>, revoke: bool, objects: &'static str },
    /// `GRANT role [, role] TO member [, member]`: one spec per (role, member) pair.
    GrantRole(Vec<MembershipSpec>),
    AlterDefaultPrivileges(Box<pgarbor_catalog::ddl::spec::DefaultPrivilegesSpec>),
    /// `GRANT` / `REVOKE .. ON PARAMETER ..` (amendment pgarbor-catalog-parameter-acl).
    ParameterGrant(Box<BoundParameterGrant>),
    /// `REVOKE [ADMIN | INHERIT | SET OPTION FOR] role FROM member`: one spec per pair. `option` is the
    /// one option to clear, None for the whole membership.
    RevokeRole { specs: Vec<MembershipSpec>, option: Option<pgarbor_catalog::ddl::spec::MembershipOption>, cascade: bool },
    ReassignOwned { old_roles: Vec<Oid>, new_owner: Oid },
    DropOwned { roles: Vec<Oid>, cascade: bool },
    RefreshMatView { view: Oid, with_data: bool, concurrently: bool },
    /// `tablespace` is where REINDEX (TABLESPACE name) puts the rebuilt indexes.
    Maintenance { kind: MaintenanceKind, targets: Vec<Oid>, tablespace: Option<String> },
    /// `VACUUM` / `ANALYZE` (amendment pgarbor-sql-statistics).
    Vacuum(Box<BoundVacuum>),

    // --- session / transaction / utility ---
    Transaction(TransactionStmt),
    Set(SetStmt),
    /// `ALTER SYSTEM SET name = values`; `values` None is `RESET name`, `name` None `RESET ALL`.
    AlterSystem { name: Option<String>, values: Option<Vec<String>> },
    /// `SET [LOCAL] ROLE name` (`None` = `ROLE NONE` / RESET ROLE).
    SetRole { role: Option<String>, local: bool },
    /// `SET [LOCAL] SESSION AUTHORIZATION name` (`None` = DEFAULT).
    SetSessionAuthorization { user: Option<String>, local: bool },
    /// `RESET name`; `None` = `RESET ALL`.
    Reset(Option<String>),
    /// `SHOW name`; `None` = `SHOW ALL`.
    Show(Option<String>),
    Prepare(Box<BoundPrepare>),
    Execute(Box<BoundExecute>),
    /// `DEALLOCATE name`; `None` = `DEALLOCATE ALL`.
    Deallocate(Option<String>),
    Copy(Box<BoundCopy>),
    Explain(Box<BoundExplain>),
    Listen(String),
    /// `UNLISTEN channel`; `None` = `UNLISTEN *`.
    Unlisten(Option<String>),
    Notify { channel: String, payload: Option<String> },
    Discard(DiscardKind),
    /// `LOAD 'filename'`.
    Load(String),
    Lock(BoundLock),
    SetConstraints(ConstraintsSet),
    Do(BoundDo),
    Call(Box<BoundCall>),
}

impl BoundStatement {
    /// Base command tag as PG prints it in CommandComplete (row counts are appended by the
    /// executor: `SELECT 5`, `INSERT 0 1`, `UPDATE 2`, `DELETE 1`, `COPY 3`, `MOVE`, ...).
    pub fn tag(&self) -> String {
        match self {
            BoundStatement::Empty => String::new(),
            BoundStatement::Noop { tag, .. } => tag.clone(),
            BoundStatement::Query(_) => "SELECT".into(),
            BoundStatement::Insert(_) => "INSERT".into(),
            BoundStatement::Update(_) => "UPDATE".into(),
            BoundStatement::Delete(_) => "DELETE".into(),
            BoundStatement::Merge(_) => "MERGE".into(),
            BoundStatement::Policy(p) => match **p {
                PolicyStmt::Create(_) => "CREATE POLICY".into(),
                PolicyStmt::Alter { .. } | PolicyStmt::Rename { .. } => "ALTER POLICY".into(),
                PolicyStmt::Drop { .. } => "DROP POLICY".into(),
            },
            BoundStatement::Rule(r) => match **r {
                RuleStmt::Create { .. } | RuleStmt::ReplaceViewQuery { .. } => "CREATE RULE".into(),
                RuleStmt::Rename { .. } => "ALTER RULE".into(),
                RuleStmt::Drop { .. } => "DROP RULE".into(),
            },
            BoundStatement::Rewritten(r) => match r.tag_query.and_then(|i| r.queries.get(i)) {
                Some(q) => q.tag(),
                None => r.default_tag.into(),
            },
            BoundStatement::CreateTableAs(_) => "SELECT".into(),
            BoundStatement::Truncate(_) => "TRUNCATE TABLE".into(),
            BoundStatement::CreateSchema { .. } => "CREATE SCHEMA".into(),
            BoundStatement::CreateTable(t) if t.kind == RelKind::ForeignTable => "CREATE FOREIGN TABLE".into(),
            BoundStatement::CreateTable(_) => "CREATE TABLE".into(),
            BoundStatement::CreateIndex(_) => "CREATE INDEX".into(),
            BoundStatement::CreateView(v) => {
                if v.spec.materialized { "CREATE MATERIALIZED VIEW".into() } else { "CREATE VIEW".into() }
            }
            BoundStatement::CreateSequence(_) => "CREATE SEQUENCE".into(),
            BoundStatement::CreateEnum(_) | BoundStatement::CreateComposite(_) => "CREATE TYPE".into(),
            BoundStatement::CreateDomain(_) => "CREATE DOMAIN".into(),
            BoundStatement::Trigger(t) => t.tag().into(),
            BoundStatement::CreateFunction(f) => {
                if matches!(f.function.kind, pgarbor_catalog::model::FuncKind::Procedure) {
                    "CREATE PROCEDURE".into()
                } else {
                    "CREATE FUNCTION".into()
                }
            }
            BoundStatement::CreateRole(_) => "CREATE ROLE".into(),
            BoundStatement::CreateDatabase(_) => "CREATE DATABASE".into(),
            BoundStatement::AlterTable(a) => match a.keyword {
                AlterRelKeyword::Table => "ALTER TABLE".into(),
                AlterRelKeyword::View => "ALTER VIEW".into(),
                AlterRelKeyword::MaterializedView => "ALTER MATERIALIZED VIEW".into(),
                AlterRelKeyword::Index => "ALTER INDEX".into(),
                AlterRelKeyword::Sequence => "ALTER SEQUENCE".into(),
                AlterRelKeyword::ForeignTable => "ALTER FOREIGN TABLE".into(),
                AlterRelKeyword::Type => "ALTER TYPE".into(),
            },
            BoundStatement::Alter(a) => a.tag().into(),
            BoundStatement::Drop(d) => format!("DROP {}", drop_kind_word(d.kind)),
            BoundStatement::DropDatabase { .. } => "DROP DATABASE".into(),
            BoundStatement::CreateTablespace(_) => "CREATE TABLESPACE".into(),
            BoundStatement::DropTablespace { .. } => "DROP TABLESPACE".into(),
            BoundStatement::Comment { .. } => "COMMENT".into(),
            BoundStatement::LargeObject { change: LargeObjectChange::Comment(_), .. } => "COMMENT".into(),
            BoundStatement::LargeObject { change: LargeObjectChange::Owner(_), .. } => "ALTER LARGE OBJECT".into(),
            BoundStatement::Ext(e) => e.tag().into(),
            BoundStatement::Grant { revoke, .. } => if *revoke { "REVOKE".into() } else { "GRANT".into() },
            BoundStatement::GrantRole(_) => "GRANT ROLE".into(),
            BoundStatement::AlterDefaultPrivileges(_) => "ALTER DEFAULT PRIVILEGES".into(),
            BoundStatement::ParameterGrant(g) => if g.revoke { "REVOKE".into() } else { "GRANT".into() },
            BoundStatement::RevokeRole { .. } => "REVOKE ROLE".into(),
            BoundStatement::ReassignOwned { .. } => "REASSIGN OWNED".into(),
            BoundStatement::DropOwned { .. } => "DROP OWNED".into(),
            BoundStatement::RefreshMatView { .. } => "REFRESH MATERIALIZED VIEW".into(),
            BoundStatement::Vacuum(v) => (if v.vacuum { "VACUUM" } else { "ANALYZE" }).to_string(),
            BoundStatement::Maintenance { kind, .. } => match kind {
                MaintenanceKind::Reindex
                | MaintenanceKind::ReindexConcurrently { .. }
                | MaintenanceKind::ReindexMultiple(_)
                | MaintenanceKind::ReindexEmptySchema { .. }
                | MaintenanceKind::ReindexNotOwner { .. } => "REINDEX",
                MaintenanceKind::Cluster { .. } => "CLUSTER",
                MaintenanceKind::Checkpoint => "CHECKPOINT",
            }
            .into(),
            BoundStatement::Transaction(t) => match t {
                TransactionStmt::Begin(_) => "BEGIN".into(),
                TransactionStmt::Commit { .. } => "COMMIT".into(),
                TransactionStmt::Rollback { .. } => "ROLLBACK".into(),
                TransactionStmt::Savepoint(_) => "SAVEPOINT".into(),
                TransactionStmt::ReleaseSavepoint(_) => "RELEASE".into(),
                TransactionStmt::RollbackToSavepoint(_) => "ROLLBACK".into(),
                TransactionStmt::SetTransaction(_)
                | TransactionStmt::ImportSnapshot(_)
                | TransactionStmt::SetSessionCharacteristics(_) => "SET".into(),
                TransactionStmt::PrepareTransaction(_) => "PREPARE TRANSACTION".into(),
                TransactionStmt::CommitPrepared(_) => "COMMIT PREPARED".into(),
                TransactionStmt::RollbackPrepared(_) => "ROLLBACK PREPARED".into(),
            },
            BoundStatement::Set(_) | BoundStatement::SetRole { .. } | BoundStatement::SetSessionAuthorization { .. } => {
                "SET".into()
            }
            BoundStatement::Reset(_) => "RESET".into(),
            BoundStatement::Show(_) => "SHOW".into(),
            BoundStatement::Prepare(_) => "PREPARE".into(),
            BoundStatement::Execute(_) => "EXECUTE".into(),
            BoundStatement::Deallocate(_) => "DEALLOCATE".into(),
            BoundStatement::Copy(_) => "COPY".into(),
            BoundStatement::Explain(_) => "EXPLAIN".into(),
            BoundStatement::Listen(_) => "LISTEN".into(),
            BoundStatement::Unlisten(_) => "UNLISTEN".into(),
            BoundStatement::Notify { .. } => "NOTIFY".into(),
            BoundStatement::Load(_) => "LOAD".into(),
            BoundStatement::Discard(d) => match d {
                DiscardKind::All => "DISCARD ALL".into(),
                DiscardKind::Plans => "DISCARD PLANS".into(),
                DiscardKind::Sequences => "DISCARD SEQUENCES".into(),
                DiscardKind::Temp => "DISCARD TEMP".into(),
            },
            BoundStatement::Lock(_) => "LOCK TABLE".into(),
            BoundStatement::SetConstraints(_) => "SET CONSTRAINTS".into(),
            BoundStatement::AlterSystem { .. } => "ALTER SYSTEM".into(),
            BoundStatement::Do(_) => "DO".into(),
            BoundStatement::Call(_) => "CALL".into(),
        }
    }

    /// Result columns a client sees for this statement (Describe / RowDescription), or `None` when
    /// the statement returns no rows. `EXECUTE` returns `None` here: the session resolves it through
    /// the prepared statement. `SHOW name` returns one `text` column named `name`; `SHOW ALL`
    /// (name, setting, description); `EXPLAIN` one `text` column `QUERY PLAN` (`XML`/`JSON`/`YAML`
    /// formats use the matching type name as column name and type `xml`/`json`/`text`).
    pub fn result_columns(&self) -> Option<Vec<OutputColumn>> {
        fn text_col(name: &str) -> OutputColumn {
            OutputColumn { name: name.to_string(), ty: TypeId::TEXT, origin: None }
        }
        match self {
            BoundStatement::Query(q) => Some(q.output.clone()),
            BoundStatement::Insert(i) => returning_columns(&i.returning),
            BoundStatement::Update(u) => returning_columns(&u.returning),
            BoundStatement::Delete(d) => returning_columns(&d.returning),
            BoundStatement::Merge(m) => returning_columns(&m.returning),
            BoundStatement::Rewritten(r) => r.tag_query.and_then(|i| r.queries.get(i)).and_then(|q| q.result_columns()),
            BoundStatement::Show(None) => Some(vec![text_col("name"), text_col("setting"), text_col("description")]),
            BoundStatement::Show(Some(n)) => Some(vec![text_col(n)]),
            BoundStatement::Explain(e) => Some(vec![match e.options.format {
                ExplainFormat::Text => text_col("QUERY PLAN"),
                ExplainFormat::Json => {
                    OutputColumn { name: "QUERY PLAN".into(), ty: TypeId::JSON, origin: None }
                }
                ExplainFormat::Xml => {
                    OutputColumn { name: "QUERY PLAN".into(), ty: TypeId::of(pgarbor_types::oids::XML), origin: None }
                }
                ExplainFormat::Yaml => text_col("QUERY PLAN"),
            }]),
            BoundStatement::Call(c) => (!c.columns.is_empty()).then(|| c.columns.clone()),
            _ => None,
        }
    }

    /// Statements that read or write relation data (go through `pgarbor_plan::plan`).
    pub fn is_plannable(&self) -> bool {
        matches!(
            self,
            BoundStatement::Query(_)
                | BoundStatement::Insert(_)
                | BoundStatement::Update(_)
                | BoundStatement::Delete(_)
                | BoundStatement::Merge(_)
                | BoundStatement::CreateTableAs(_)
        )
    }

    /// Plannable statements whose query is started when the statement runs. `CREATE TABLE AS query
    /// WITH NO DATA` only takes the query's columns: PG neither plans it nor checks its privileges.
    pub fn starts_query(&self) -> bool {
        match self {
            BoundStatement::CreateTableAs(ctas) => ctas.with_data || ctas.from_execute,
            _ => self.is_plannable(),
        }
    }
}

fn returning_columns(r: &[TargetEntry]) -> Option<Vec<OutputColumn>> {
    if r.is_empty() {
        return None;
    }
    Some(
        r.iter()
            .filter(|t| !t.junk)
            .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: t.origin })
            .collect(),
    )
}

fn drop_kind_word(k: DropKind) -> &'static str {
    match k {
        DropKind::Table => "TABLE",
        DropKind::View => "VIEW",
        DropKind::MaterializedView => "MATERIALIZED VIEW",
        DropKind::Index => "INDEX",
        DropKind::Sequence => "SEQUENCE",
        DropKind::ForeignTable => "FOREIGN TABLE",
        DropKind::Type => "TYPE",
        DropKind::Domain => "DOMAIN",
        DropKind::Schema => "SCHEMA",
        DropKind::Function => "FUNCTION",
        DropKind::Procedure => "PROCEDURE",
        DropKind::Routine => "ROUTINE",
        DropKind::Aggregate => "AGGREGATE",
        DropKind::Role => "ROLE",
    }
}
