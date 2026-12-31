//! Materialized view / relation option actions and routine AST nodes (split from `extra_stmt.rs`).

use sqlparser::ast::{DataType, Expr, Ident, ObjectName};
use sqlparser::tokenizer::Span;

use crate::extra_stmt::RoutineKind;
use crate::ir::stmt::Overriding;
use crate::parser::Parsed;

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
