//! Typed side-table payloads for parser rewrite placeholders (`TABLESAMPLE`, `GROUP BY DISTINCT`,
//! `FETCH ... WITH TIES`, indirected DML targets, and `ON CONFLICT` markers).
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

/// Typed payload of a query/DML rewrite placeholder keyed by its exact token [`Span`].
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
}

/// A typed syntax rewrite marker paired with its synthetic placeholder token span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxMarkerEntry {
    pub span: Span,
    pub marker: SyntaxMarker,
}
