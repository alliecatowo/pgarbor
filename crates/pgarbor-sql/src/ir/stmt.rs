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

#[path = "stmt_ddl.rs"]
mod stmt_ddl;
pub use stmt_ddl::*;

#[path = "stmt_util.rs"]
mod stmt_util;
pub use stmt_util::*;
