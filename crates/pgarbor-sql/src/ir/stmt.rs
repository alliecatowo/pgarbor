//! Bound statements: the typed, name-resolved form of every SQL statement PGArbor accepts.
//! Plain data, fully implemented, frozen (v1). Produced by `binder::bind`, consumed by
//! `pgarbor_plan::plan` (queries and DML) and `pgarbor_exec` (DDL, utility statements).
//!
//! ## Design rules
//! * **DDL carries the catalog's own spec structs.** `CreateTable(CreateTableSpec)`,
//!   `CreateIndex(IndexSpec)`, ... are exactly the inputs of the matching `CatalogTxn` methods
//!   (`pgarbor_catalog::ddl::spec`). There is no parallel DDL IR; ALTER actions map one-to-one onto
//!   `CatalogTxn` methods (the doc of every [`AlterTableCmd`] / [`AlterAction`] variant names the
//!   method the executor calls).
//! * **DROP carries names, not OIDs** (`DropTarget`): the catalog's `drop_by_names` resolves them
//!   because NOTICE/ERROR wording depends on the lookup outcome.
//! * **A statement is bound against the catalog snapshot current at ITS start** and nothing else:
//!   binding is pure (no catalog writes, no side effects), so READ COMMITTED DDL can re-bind and
//!   retry (catalog protocol step 2). In `CREATE TABLE t(..); INSERT INTO t ..` the INSERT is bound
//!   only after the CREATE executed.
//! * Statements the engine accepts but treats as a no-op (`SET CONSTRAINTS`, `CHECKPOINT`, ...)
//!   are `Noop`/`Maintenance`, never silently dropped: the tag and notices still reach the client.
//! * Result shape for Describe: [`BoundStatement::result_columns`].
use super::expr::BoundExpr;
use super::query::{BoundCte, BoundQuery, FromItem, OutputColumn, RangeEntry, TargetEntry};
use pgarbor_catalog::ddl::alter_column::{ColumnAttribute, ReplicaIdentitySetting};
use pgarbor_catalog::ddl::drop_stmt::{DropKind, DropTarget};
use pgarbor_catalog::ddl::ext_spec::QName;
use pgarbor_catalog::ddl::function::FunctionChanges;
use pgarbor_catalog::ddl::spec::*;
use pgarbor_catalog::ddl::tablespace::MovedKind;
use pgarbor_catalog::ddl::trigger::{TriggerSelector, TriggerSpec};
use pgarbor_catalog::ddl::typedef::EnumPosition;
use pgarbor_catalog::model::{
    Function, GeneratedKind, IdentityKind, ObjClass, ObjectAddress, RelKind, StoredExpr, TriggerEnabled,
};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::TypeId;

// ---------------------------------------------------------------------------------------------
// DML target description
// ---------------------------------------------------------------------------------------------

/// A column of a DML target table, with everything INSERT/UPDATE needs bound ahead of time.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TargetColumn {
    pub attnum: i16,
    pub name: String,
    pub ty: TypeId,
    pub dropped: bool,
    pub not_null: bool,
    pub collation: Oid,
    /// Effective default for this column when the statement does not supply a value: the column's
    /// `DEFAULT` expression, or `nextval('seq')` for IDENTITY columns; `None` = NULL.
    /// Expressions reference columns of the target as `Column{levels_up:0, rt_index: 1, attnum}`.
    pub default: Option<BoundExpr>,
    pub identity: Option<IdentityKind>,
    /// Generated column: kind and the (bound) generation expression.
    pub generated: Option<(GeneratedKind, BoundExpr)>,
}

/// A CHECK constraint to enforce on every new row version.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TargetCheck {
    pub constraint: Oid,
    pub name: String,
    /// Boolean expression over the target's own columns (`Column{rt_index: 1, ..}`), parsed from
    /// `Constraint::check` and bound once. NOT ENFORCED constraints are omitted.
    pub expr: BoundExpr,
}

/// The relation modified by INSERT / UPDATE / DELETE / COPY FROM.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct TargetTable {
    pub oid: Oid,
    pub namespace: Oid,
    pub schema: String,
    pub name: String,
    pub kind: RelKind,
    /// One entry per attnum slot (index = attnum - 1), dropped columns included.
    pub columns: Vec<TargetColumn>,
    pub checks: Vec<TargetCheck>,
    /// WITH CHECK OPTIONs of auto-updatable views and row-level security policies that every new row
    /// version must satisfy (amendment pgarbor-sql-rewrite-rls-merge). Expressions over the target's own columns
    /// (`Column{rt_index: 1, ..}`).
    pub wco: Vec<TargetWco>,
    /// As [`crate::ir::AccessNeeded::check_as`], for the write itself.
    pub check_as: Option<Oid>,
    /// Privileges the statement needs besides the write: `SELECT` on the target's columns it reads, and
    /// everything on the views it was retargeted through (amendment pgarbor-sql-view-write-privileges).
    pub requires: Vec<RulePrivilege>,
}

/// The row a planned [`TargetWco`] reads is the table's columns followed by the system columns, the one
/// with attnum `-k` at place `k - 1`: `ctid`, `xmin`, `cmin`, `xmax`, `cmax`, `tableoid`.
pub const WCO_SYSTEM_COLUMNS: u32 = 6;

/// Kind of a [`TargetWco`] (PG `WCOKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WcoKind {
    /// `WITH [LOCAL|CASCADED] CHECK OPTION` of a view: 44000 `new row violates check option for view "v"`.
    ViewCheck,
    /// Row-level security INSERT / UPDATE WITH CHECK: 42501 `new row violates row-level security policy ...`.
    RlsInsert,
    RlsUpdate,
    /// USING quals a MERGE applies to the existing row once it has chosen UPDATE / DELETE: 42501
    /// `target row violates row-level security policy ... (USING expression) ...`.
    RlsMergeUpdate,
    RlsMergeDelete,
    /// USING quals of the existing row an `ON CONFLICT DO UPDATE` is about to update: 42501
    /// `new row violates row-level security policy ... (USING expression) ...`.
    RlsConflict,
    /// The condition of a view an `ON CONFLICT DO UPDATE` goes through, over the existing row: 55000
    /// `conflicting row is not visible through view "v"`.
    ViewConflict,
}

/// One WITH CHECK OPTION (PG `WithCheckOption`).
#[derive(Clone, Debug, PartialEq)]
pub struct TargetWco {
    pub kind: WcoKind,
    /// View or table name used in the error message.
    pub relname: String,
    /// Restrictive policy name (RLS), named in the message.
    pub polname: Option<String>,
    pub expr: BoundExpr,
}

impl TargetTable {
    /// Non-dropped columns.
    pub fn live_columns(&self) -> impl Iterator<Item = &TargetColumn> {
        self.columns.iter().filter(|c| !c.dropped)
    }
    pub fn column(&self, attnum: i16) -> Option<&TargetColumn> {
        if attnum < 1 {
            return None;
        }
        self.columns.get(attnum as usize - 1)
    }
}

/// `INSERT ... OVERRIDING {SYSTEM|USER} VALUE`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overriding {
    System,
    User,
}

/// Row source of an INSERT.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum InsertSource {
    /// `VALUES (..), (..)`: cells already coerced (assignment context) to the target column types
    /// in `BoundInsert::columns` order; may contain `SetToDefault`.
    Values(Vec<Vec<BoundExpr>>),
    /// `INSERT ... SELECT ...`: query output columns, coerced via casts inside the query where
    /// needed (the binder appends a coercing projection when types differ).
    Query(Box<BoundQuery>),
    /// `DEFAULT VALUES`.
    DefaultValues,
}

/// One assignment target (`SET col = ...`). Subscript / field assignment (`SET a[1] = ..`,
/// `SET c.f = ..`) is not representable yet (sqlparser's `AssignmentTarget` cannot express it).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct AssignTarget {
    pub attnum: i16,
    pub name: String,
    pub ty: TypeId,
}

/// `SET a = expr` or `SET (a, b) = (e1, e2)` / `= (SELECT ..)`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    pub targets: Vec<AssignTarget>,
    /// One target: the value coerced to the column type (may be `SetToDefault`). Several targets:
    /// a `Row` of per-target coerced expressions, or a `SubLink{kind: Row}` returning that many
    /// columns (each already coerced by the binder inside the sub-query's projection).
    pub value: BoundExpr,
}

/// `ON CONFLICT` arbiter selection (PG `InferClause`).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Arbiter {
    /// Unique / primary-key indexes inferred from `ON CONFLICT (cols)` or named by `ON CONSTRAINT`.
    /// Empty together with `any_unique = true` for a bare `ON CONFLICT DO NOTHING`.
    pub indexes: Vec<Oid>,
    pub any_unique: bool,
    /// `ON CONFLICT (cols) WHERE pred` partial-index predicate (over the target columns).
    pub index_predicate: Option<BoundExpr>,
    /// The clause as written, for printing a stored definition.
    pub spec: ArbiterSpec,
}

/// The `COLLATE` and operator class written on one inference element (PG `InferenceElem`).
#[derive(Clone, Debug, PartialEq)]
pub struct InferenceQual {
    /// Index into the inference elements.
    pub element: usize,
    /// 0 = not written.
    pub opclass: pgarbor_common::Oid,
    /// 0 = not written.
    pub collation: pgarbor_common::Oid,
}

/// What was written after `ON CONFLICT` (amendment pgarbor-sql-routine-statements).
#[derive(Clone, Debug, PartialEq)]
pub enum ArbiterSpec {
    /// No target.
    Any,
    /// `ON CONSTRAINT name`.
    Constraint { name: String, oid: Oid },
    /// `(elements) [WHERE predicate]`, over the target's columns, in written order.
    Inferred { elements: Vec<BoundExpr>, predicate: Option<BoundExpr>, quals: Vec<InferenceQual> },
}

/// Range-table alias of a query source inside the projection that converts its columns to the types of the
/// INSERT target.
pub const COERCED_SOURCE_ALIAS: &str = "*SELECT*";

/// The `DO NOTHING` / `DO UPDATE` action.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictAction {
    DoNothing,
    DoUpdate {
        assignments: Vec<Assignment>,
        /// `WHERE` over the existing row (`rt_index` = target) and `excluded` (`excluded_rt`).
        where_: Option<BoundExpr>,
    },
}

/// INSERT ... ON CONFLICT.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundOnConflict {
    pub arbiter: Arbiter,
    pub action: ConflictAction,
    /// Range-table index of the `excluded` pseudo relation.
    pub excluded_rt: u32,
}

/// Bound INSERT.
///
/// `range_table[0]` (rt_index 1) is the target relation; with ON CONFLICT DO UPDATE
/// `range_table[1]` (rt_index 2) is `excluded`. `returning` expressions and `ON CONFLICT` expressions
/// reference those entries.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundInsert {
    pub target: TargetTable,
    pub range_table: Vec<RangeEntry>,
    pub ctes: Vec<BoundCte>,
    /// Target attnums in source-column order (explicit column list, or all non-dropped columns in
    /// attnum order; for `DefaultValues` empty).
    pub columns: Vec<i16>,
    pub source: InsertSource,
    /// Whether the binder wrapped the query source in a column-coercion projection.
    pub source_coercion: bool,
    pub overriding: Option<Overriding>,
    pub on_conflict: Option<BoundOnConflict>,
    pub returning: Vec<TargetEntry>,
    /// Range entries of the `old` and `new` rows; 0 unless `returning` reads one of them. Never scanned.
    pub old_rt: u32,
    pub new_rt: u32,
    /// The column list as written, kept only when an entry has a subscript or field selector:
    /// `source` holds one folded value per column, which the deparser cannot print back.
    pub written: Option<Box<WrittenInsert>>,
}

/// A rule command (`binder::rule_ddl`), executed by the catalog writer.
#[derive(Clone, Debug, PartialEq)]
pub enum RuleStmt {
    Create { table: Oid, rule: Box<pgarbor_catalog::model::Rule>, or_replace: bool },
    /// `CREATE OR REPLACE RULE "_RETURN" ... ON SELECT` over a view.
    ReplaceViewQuery { view: Oid, query: StoredExpr, or_replace: bool },
    Rename { table: Oid, name: String, new_name: String },
    Drop { table: Oid, name: String, if_exists: bool },
}

/// A data-modifying statement after rule rewriting (PG `QueryRewrite`): the queries that replace it, in
/// execution order.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundRewritten {
    pub queries: Vec<BoundStatement>,
    /// The query whose rows and count the client sees; `None` reports `default_tag`.
    pub tag_query: Option<usize>,
    pub default_tag: &'static str,
    /// Privileges the replaced statements need on their own targets, which the queries that replace
    /// them may not touch.
    pub requires: Vec<RulePrivilege>,
}

/// A relation privilege (`acl_mode` bits, over `columns`) that a rewritten statement requires.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulePrivilege {
    pub table: Oid,
    pub mode: u32,
    pub columns: Vec<i16>,
    pub check_as: Option<Oid>,
}

/// Bound UPDATE. `range_table[target_rt - 1]` is the target; FROM items follow.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundUpdate {
    pub target: TargetTable,
    pub target_rt: u32,
    pub range_table: Vec<RangeEntry>,
    pub ctes: Vec<BoundCte>,
    /// `UPDATE .. FROM a, b` items (join tree over the range table).
    pub from: Vec<FromItem>,
    pub assignments: Vec<Assignment>,
    /// Row security conditions on the target, the first at the lowest security level: no function that could
    /// tell of a row they hide may see it. `where_` comes after them.
    pub policies: Vec<BoundExpr>,
    pub where_: Option<BoundExpr>,
    pub returning: Vec<TargetEntry>,
    /// As in [`BoundInsert`].
    pub old_rt: u32,
    pub new_rt: u32,
}

/// Bound DELETE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundDelete {
    pub target: TargetTable,
    pub target_rt: u32,
    pub range_table: Vec<RangeEntry>,
    pub ctes: Vec<BoundCte>,
    /// `DELETE .. USING a, b`.
    pub using: Vec<FromItem>,
    /// Row security conditions on the target, the first at the lowest security level: no function that could
    /// tell of a row they hide may see it. `where_` comes after them.
    pub policies: Vec<BoundExpr>,
    pub where_: Option<BoundExpr>,
    pub returning: Vec<TargetEntry>,
    /// As in [`BoundInsert`].
    pub old_rt: u32,
    pub new_rt: u32,
}

/// `WHEN [NOT] MATCHED [BY SOURCE|BY TARGET]` of a MERGE clause (amendment pgarbor-sql-rewrite-rls-merge).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMatchKind {
    /// `WHEN MATCHED`: a target row joined with a source row.
    Matched,
    /// `WHEN NOT MATCHED BY SOURCE`: a target row without a source row.
    NotMatchedBySource,
    /// `WHEN NOT MATCHED [BY TARGET]`: a source row without a target row.
    NotMatchedByTarget,
}

/// The action of one MERGE WHEN clause.
#[derive(Clone, Debug, PartialEq)]
pub enum MergeActionKind {
    /// `UPDATE SET ...` (assignments as for UPDATE; values reference target and source columns).
    Update { assignments: Vec<Assignment> },
    Delete,
    /// `INSERT [(cols)] [OVERRIDING ..] VALUES (..)` / `INSERT DEFAULT VALUES` (`columns` empty).
    /// `values[i]` (assignment-coerced, may be `SetToDefault`) is stored into `columns[i]`.
    Insert { columns: Vec<i16>, values: Vec<BoundExpr>, overriding: Option<Overriding> },
    DoNothing,
}

/// One `WHEN ... [AND condition] THEN action` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct BoundMergeWhen {
    pub match_kind: MergeMatchKind,
    pub condition: Option<BoundExpr>,
    pub action: MergeActionKind,
}

/// Bound MERGE (PG `transformMergeStmt`). `range_table[target_rt - 1]` is the target; the source FROM
/// item follows. Pseudo entries (never scanned) back the RETURNING-only references: `merge_action()` =
/// `Column{action_rt, 1}` (text), `old_rt` and `new_rt` as in [`BoundInsert`].
#[derive(Clone, Debug, PartialEq)]
pub struct BoundMerge {
    pub target: TargetTable,
    pub target_rt: u32,
    pub range_table: Vec<RangeEntry>,
    pub ctes: Vec<BoundCte>,
    pub source: FromItem,
    pub join_condition: BoundExpr,
    /// Quals restricting the target rows (an auto-updatable view's WHERE), over the target entry.
    pub target_quals: Vec<BoundExpr>,
    pub whens: Vec<BoundMergeWhen>,
    pub returning: Vec<TargetEntry>,
    pub action_rt: u32,
    pub old_rt: u32,
    pub new_rt: u32,
}

/// CREATE / ALTER / DROP POLICY (amendment pgarbor-sql-rewrite-rls-merge).
#[derive(Clone, Debug, PartialEq)]
pub enum PolicyStmt {
    Create(pgarbor_catalog::ddl::policy::PolicySpec),
    Alter { table: Oid, name: String, changes: pgarbor_catalog::ddl::policy::PolicyChanges },
    Rename { table: Oid, name: String, new_name: String },
    Drop { table: Oid, name: String, missing_ok: bool },
}

/// `CREATE TABLE ... AS query` / `SELECT ... INTO`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCreateTableAs {
    /// Written as `SELECT ... INTO`, which event triggers see under its own tag.
    pub select_into: bool,
    /// Columns from the query output (names after any column list), no constraints.
    pub table: CreateTableSpec,
    pub query: Box<BoundQuery>,
    /// `WITH NO DATA` = false.
    pub with_data: bool,
    /// `AS EXECUTE`: the session replaces `query` and the table's columns with those of the prepared
    /// statement before planning, which takes this and sets `from_execute`.
    pub execute: Option<Box<(BoundExecute, Vec<String>)>>,
    /// `query` came from a prepared statement. PG starts such a query even `WITH NO DATA`
    /// (`ExecuteQuery` with a zero row count), so it is planned, checked and tagged `SELECT 0`.
    pub from_execute: bool,
}

/// CREATE [MATERIALIZED] VIEW.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundCreateView {
    /// `spec.query` holds the canonical deparsed text (`deparse::deparse_query`) and the
    /// dependency list; `spec.columns` the output columns.
    pub spec: ViewSpec,
    /// The bound query (for `WITH DATA` population and for validating view definition).
    pub query: Box<BoundQuery>,
}

/// TRUNCATE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoundTruncate {
    /// Resolved tables (kind checked by the executor), in written order: the named tables, each
    /// followed by its inheritance and partition descendants.
    pub tables: Vec<Oid>,
    /// The tables the statement names, in written order. Only these get the TRUNCATE privilege
    /// check; descendants are not checked (PG `ExecuteTruncate`: "Inherited TRUNCATE commands
    /// perform access permission checks on the parent table only").
    pub named: Vec<Oid>,
    pub restart_identity: bool,
    pub cascade: bool,
}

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
#[allow(clippy::large_enum_variant)] // CONTRACT enum; boxing variants would break downstream crates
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

/// The unfolded form of an INSERT with indirected column targets.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WrittenInsert {
    /// One per column-list entry, in written order.
    pub targets: Vec<WrittenTarget>,
    /// One value per target in each `VALUES` row; empty for a query source, whose outputs already
    /// follow `targets`.
    pub rows: Vec<Vec<BoundExpr>>,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WrittenTarget {
    pub attnum: i16,
    pub path: Vec<TargetStep>,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum TargetStep {
    Field(String),
    Subscript { items: Vec<crate::ir::SubscriptItem>, is_slice: bool },
}
