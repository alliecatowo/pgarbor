//! Typed side-table payloads for parser rewrite placeholders.
//!
//! Every entry is keyed by the exact source `Span` of its synthetic placeholder token so user SQL
//! spelling the same placeholder identifier text can never collide, and entries never leak across
//! statements.
use sqlparser::tokenizer::Span;

/// Non-NUL placeholder identifier text emitted for rewritten constructs.
///
/// The text itself is never trusted for recognition; consumers always verify the exact token
/// `Span` against [`crate::table_layout::TableLayout::syntax_marker`].
pub const TABLESAMPLE_PLACEHOLDER: &str = "pgarbor_tablesample";
pub const REPEATABLE_PLACEHOLDER: &str = "pgarbor_repeatable";
pub const SUBSCRIPT_TARGET_PLACEHOLDER: &str = "pgarbor_subscript_target";
pub const INSERT_TARGET_PLACEHOLDER: &str = "pgarbor_insert_target";
pub const SUBSCRIPT_ASSIGN_PLACEHOLDER: &str = "pgarbor_subscript_assign";
pub const CONFLICT_EXPR_PLACEHOLDER: &str = "pgarbor_conflict_expr";
pub const CONFLICT_NO_TARGET_PLACEHOLDER: &str = "pgarbor_conflict_no_target";
pub const CONFLICT_TARGET_PLACEHOLDER: &str = "pgarbor_conflict_target";
pub const CONFLICT_WHERE_PLACEHOLDER: &str = "pgarbor_conflict_where";
pub const GROUP_DISTINCT_PLACEHOLDER: &str = "pgarbor_group_distinct";
pub const FETCH_TIES_PLACEHOLDER: &str = "pgarbor_fetch_with_ties";
pub const FN_ATTR_COST_PLACEHOLDER: &str = "pgarbor_fn_attr_cost";
pub const FN_ATTR_ROWS_PLACEHOLDER: &str = "pgarbor_fn_attr_rows";
pub const FN_ATTR_LEAKPROOF_PLACEHOLDER: &str = "pgarbor_fn_attr_leakproof";
pub const PCT_TYPE_PLACEHOLDER: &str = "pgarbor_pct_type";
pub const ALTER_TYPE_COLLATE_PLACEHOLDER: &str = "pgarbor_type_collate";
pub const TABLE_NOT_NULL_PLACEHOLDER: &str = "pgarbor_table_not_null";
pub const ONLY_PLACEHOLDER: &str = "pgarbor_only";
pub const PARTITION_COLUMN_PLACEHOLDER: &str = "pgarbor_partition_column";
pub const RETURNING_ALIAS_PLACEHOLDER: &str = "pgarbor_returning_alias";
pub const VARIADIC_PLACEHOLDER: &str = "pgarbor_variadic";
pub const SYMMETRIC_PLACEHOLDER: &str = "pgarbor_symmetric";
pub const UNNAMED_PARAM_PLACEHOLDER: &str = "pgarbor_unnamed_param";
pub const NO_FROM_PLACEHOLDER: &str = "pgarbor_no_from";
pub const PARENTHESIZED_QUERY_PLACEHOLDER: &str = "pgarbor_parenthesized_query";
pub const QUANTIFIED_OPERATOR_PLACEHOLDER: &str = "pgarbor_quantified_operator";
pub const CURRENT_OF_PLACEHOLDER: &str = "pgarbor_current_of";
pub const CTE_SEARCH_CYCLE_PLACEHOLDER: &str = "pgarbor_search_cycle";
pub const TABLESPACE_PLACEHOLDER: &str = "pgarbor_tablespace";
pub const TABLE_AM_PLACEHOLDER: &str = "pgarbor_table_am";
pub const MAINTAIN_PRIVILEGE_PLACEHOLDER: &str = "pgarbor_maintain_priv";
pub const SET_PRIVILEGE_PLACEHOLDER: &str = "pgarbor_set_priv";
pub const ALTER_SYSTEM_PRIVILEGE_PLACEHOLDER: &str = "pgarbor_alter_system_priv";
pub const JSON_UNIQUE_KEYS_PLACEHOLDER: &str = "pgarbor_json_unique_keys";
pub const SQLJSON_PLACEHOLDER: &str = "pgarbor_sqljson";
pub const IS_JSON_PLACEHOLDER: &str = "pgarbor_is_json";
pub const JSON_CTOR_UNIQUE_PLACEHOLDER: &str = "pgarbor_json_ctor_unique";
pub const VALUE_FORMAT_PLACEHOLDER: &str = "pgarbor_json_value_format";
pub const OUTPUT_FORMAT_PLACEHOLDER: &str = "pgarbor_json_output_format";
pub const ROWS_FROM_PLACEHOLDER: &str = "pgarbor_rows_from";
pub const ROWS_FROM_COLDEF_PLACEHOLDER: &str = "pgarbor_rows_from_coldef";
pub const STAR_PLACEHOLDER: &str = "pgarbor_star";
pub const XML_PLACEHOLDER: &str = "pgarbor_xml";
pub const IS_DOCUMENT_PLACEHOLDER: &str = "pgarbor_is_document";
pub const FROM_EXPR_PLACEHOLDER: &str = "pgarbor_from_expr";
pub const ADDED_COLUMN_OPTIONS_PLACEHOLDER: &str = "pgarbor_column_options";
pub const WITHOUT_OVERLAPS_PLACEHOLDER: &str = "pgarbor_without_overlaps";
pub const LOCK_PLACEHOLDER: &str = "pgarbor_lock";
pub const LOCK_QUALIFIED_PLACEHOLDER: &str = "pgarbor_lock_qualified";

/// Typed payload of a parser rewrite placeholder keyed by its exact token [`Span`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyntaxMarker {
    /// `TABLESAMPLE` clause method qualifier inside table hints.
    Tablesample,
    /// `REPEATABLE (seed)` clause qualifier inside table hints.
    Repeatable,
    /// Indirected `UPDATE SET col[...] = ...` target marker (`col.<marker>`).
    SubscriptTarget,
    /// Indirected `INSERT INTO t (col...)` or multi-column `SET` entry carrying its source text.
    InsertTarget(String),
    /// Subscripted `UPDATE SET` RHS wrapper call (`<marker>(target, value)`).
    SubscriptAssign,
    /// Expression element of an `ON CONFLICT (...)` inference list with optional opclass/ordering.
    ConflictExpr {
        expr: String,
        opclass: String,
        order: &'static str,
    },
    /// Synthetic inference element standing for missing target on `ON CONFLICT DO UPDATE`.
    ConflictNoTarget,
    /// Leading marker carrying the `(` span of a nonempty `ON CONFLICT (...)` inference list.
    ConflictTarget,
    /// Trailing marker carrying the `WHERE` predicate source text of `ON CONFLICT (...) WHERE ...`.
    ConflictWhere(String),
    /// Leading marker item of a `GROUP BY DISTINCT ...` clause.
    GroupDistinct,
    /// Wrapper call around the count of `FETCH FIRST (c_expr) ROWS WITH TIES`.
    FetchWithTies,
    /// Synthetic `SET "<placeholder>" TO <n>` carrying `COST n` on `CREATE FUNCTION`.
    FnAttrCost,
    /// Synthetic `SET "<placeholder>" TO <n>` carrying `ROWS n` on `CREATE FUNCTION`.
    FnAttrRows,
    /// Synthetic `SET "<placeholder>" TO {0|1}` carrying `[NOT] LEAKPROOF` on `CREATE FUNCTION`.
    FnAttrLeakproof,
    /// Synthetic type identifier carrying `rel.col%TYPE` parts (lowercased unquoted, verbatim quoted).
    PctType(Vec<String>),
    /// Wrapper function carrying the `COLLATE` clause of `ALTER COLUMN ... TYPE`.
    AlterTypeCollate,
    /// Marker operand standing for a table constraint `NOT NULL col` inside `CHECK (<placeholder> + col)`.
    TableNotNull,
    /// Leading qualifier part marking `ONLY name`.
    Only,
    /// Placeholder column type for `PARTITION OF` / `OF type` column option entries.
    PartitionColumnType,
    /// Leading qualifier part of a `RETURNING WITH (OLD|NEW AS alias)` option item.
    ReturningAlias,
    /// Synthetic named-argument marker for `VARIADIC` (with optional `name` and `quoted` flag).
    Variadic {
        name: Option<String>,
        quoted: bool,
    },
    /// Wrapper call around the lower bound of `BETWEEN SYMMETRIC low AND high`.
    Symmetric,
    /// Placeholder name for an unnamed `CREATE PROCEDURE` parameter.
    UnnamedParam,
    /// Placeholder table added to `SELECT` with no target list.
    NoFrom,
    /// Placeholder CTE added to parenthesized compound set operands `((SELECT ..) UNION ..)`.
    ParenthesizedQuery,
    /// Marker element standing for a rewritten quantified operator (`op ANY (...)`).
    QuantifiedOperator(String),
    /// Function standing for `WHERE CURRENT OF cursor`.
    CurrentOf,
    /// Placeholder CTE carrying encoded `SEARCH`/`CYCLE` records.
    CteSearchCycle(String),
    /// Leading qualifier part carrying `TABLESPACE name`.
    Tablespace(String),
    /// Leading qualifier part carrying `USING <access method>`.
    TableAm(String),
    /// Synthetic `ROLE "<placeholder>"` privilege marker for `MAINTAIN`.
    MaintainPrivilege,
    /// Synthetic `ROLE "<placeholder>"` privilege marker for `SET`.
    SetPrivilege,
    /// Synthetic `ROLE "<placeholder>"` privilege marker for `ALTER SYSTEM`.
    AlterSystemPrivilege,
    /// `JSON_OBJECT`/`JSON_OBJECTAGG`/`JSON_ARRAY`/`JSON_ARRAYAGG` with `WITH UNIQUE` and/or `FORMAT JSON`.
    JsonOutputFormat {
        name: String,
        unique: bool,
        note: Option<String>,
    },
    /// Function standing for a rewritten SQL/JSON call.
    SqlJson,
    /// Identifier standing for `x IS [NOT] JSON [kind] [WITH UNIQUE KEYS]`.
    IsJson {
        negated: bool,
        kind: &'static str,
        unique: bool,
    },
    /// Function standing for `JSON(x ...)` with `WITH UNIQUE KEYS`.
    JsonCtorUnique,
    /// Wrapper call around a constructor argument that has `FORMAT JSON`.
    ValueFormat,
    /// Table function standing for `ROWS FROM (...)`.
    RowsFrom,
    /// Wrapper call carrying a `ROWS FROM` member's column definition list.
    RowsFromColdef,
    /// Field identifier standing for the `*` of `(expr).*`.
    ParenStar,
    /// Function standing for a rewritten SQL/XML construct.
    Xml,
    /// Identifier standing for `x IS [NOT] DOCUMENT`.
    IsDocument {
        negated: bool,
    },
    /// Wrapper function standing for a `func_expr_common_subexpr` written as a FROM item.
    FromExpr,
    /// Synthetic `CHECK (<placeholder>(name, value, ...))` carrying `ADD COLUMN ... OPTIONS (...)`.
    AddedColumnOptions,
    /// Operator class placeholder marking `WITHOUT OVERLAPS` on a primary/unique key column.
    WithoutOverlaps,
    /// Marks the final column identifier of a foreign key preceded by `PERIOD`.
    PeriodColumn,
    /// Leading qualifier part carrying the lock strength of a rewritten `FOR ...` clause.
    LockStrength(crate::ir::LockStrength),
    /// Listed relation name in `FOR ... OF` that included a schema qualifier.
    LockQualified,
}

/// A typed syntax rewrite marker paired with its synthetic placeholder token span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxMarkerEntry {
    pub span: Span,
    pub marker: SyntaxMarker,
}
