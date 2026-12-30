//! Shared internal and public types for access path selection (`index`).
use pgarbor_catalog::Index;
use pgarbor_common::Oid;
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::TypeId;

use crate::plan::IndexBounds;

/// PG `DEFAULT_EQ_SEL`.
pub(super) const DEFAULT_EQ_SEL: f64 = 0.005;

/// Comparison of a qual against one key column, normalized to `key OP value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cmp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
    /// `key = ANY (array)`.
    AnyEq,
    /// `key IS NULL`.
    IsNull,
    /// `key IS NOT NULL`.
    NotNull,
}

impl Cmp {
    pub(super) fn from_op(name: &str) -> Option<Cmp> {
        match name {
            "=" => Some(Cmp::Eq),
            "<" | "~<~" => Some(Cmp::Lt),
            "<=" | "~<=~" => Some(Cmp::Le),
            ">" | "~>~" => Some(Cmp::Gt),
            ">=" | "~>=~" => Some(Cmp::Ge),
            _ => None,
        }
    }

    /// The operator with its operands swapped (`value < key` is `key > value`).
    pub(super) fn commute(self) -> Cmp {
        match self {
            Cmp::Lt => Cmp::Gt,
            Cmp::Le => Cmp::Ge,
            Cmp::Gt => Cmp::Lt,
            Cmp::Ge => Cmp::Le,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyIdentity {
    Column(i16),
    Expression(usize),
}

/// One conjunct that can be used as an index condition on a key of the scanned relation.
#[derive(Clone, Debug)]
pub(super) struct QualInfo {
    /// Position of the conjunct in the quals it was taken from.
    pub(super) pos: usize,
    pub(super) key: KeyIdentity,
    /// Type of the key column.
    pub(super) key_ty: TypeId,
    /// Type of the key side as the operator sees it: `col::bpchar` is a relabel of a text column, and the
    /// operator (`bpchar = bpchar`) belongs to another operator family than `text = text`.
    pub(super) operand: Oid,
    /// What the builtin operator classes take the operator for; `None` for any other operator, which
    /// only a user operator class can know ([`key_cmp`]).
    pub(super) cmp: Option<Cmp>,
    /// The operator as written, and whether the key is its right operand.
    pub(super) op: Oid,
    pub(super) commuted: bool,
    /// The value side (for `AnyEq`: the array expression), not yet coerced to the key type.
    pub(super) value: BoundExpr,
    /// The operator is one of the `*_pattern_ops` comparisons (`~<~` and friends).
    pub(super) pattern_op: bool,
    /// An explicit `COLLATE` on the value side, which decides the comparison's collation.
    pub(super) collation: Option<Oid>,
    /// `OpRef::collation` of the operator, 0 where it compares bytes.
    pub(super) icu_collation: Oid,
    /// The condition as an index has it: the key on the left.
    pub(super) cond: BoundExpr,
    /// `cond` says all that the conjunct does. PostgreSQL still filters by one that is only implied by it.
    pub(super) exact: bool,
}

/// `text_pattern_ops`, `varchar_pattern_ops`, `bpchar_pattern_ops` of btree.
pub(super) const PATTERN_OPCLASSES: [Oid; 3] = [4217, 4218, 4219];
/// The `C` and `POSIX` collations.
pub(super) const C_COLLATIONS: [Oid; 2] = [950, 951];

/// Recognizes a key of the index being matched by column or expression position.
pub(super) type KeyOf<'a> = dyn Fn(&BoundExpr) -> Option<(KeyIdentity, TypeId)> + 'a;

/// A conjunct that an index answers.
#[derive(Clone, Debug, PartialEq)]
pub struct MatchedQual {
    pub qual: BoundExpr,
    /// The index conditions say all that it does. Otherwise it is also in the filter.
    pub exact: bool,
}

/// Result of matching quals against one index (exposed for the join planner's parameterized
/// inner-index lookups).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct IndexMatch {
    pub index_oid: pgarbor_common::Oid,
    /// The range of the index that is read.
    pub bounds: IndexBounds,
    /// The index conditions, key on the left, by key column (`Index Cond`).
    pub conds: Vec<BoundExpr>,
    /// Key column (0-based) of each of `conds`.
    pub columns: Vec<usize>,
    /// Positions in `conds` of those that `bounds` does not enforce.
    pub tested: Vec<usize>,
    /// The conjuncts behind `conds` as the query has them (`Recheck Cond`).
    pub matched: Vec<MatchedQual>,
    /// Conjuncts left for the filter.
    pub remaining: Vec<BoundExpr>,
    /// Whole unique index covered by equalities (<= 1 row).
    pub unique_point: bool,
    /// Number of equality-covered key columns.
    pub eq_cols: usize,
}

impl IndexMatch {
    /// The conditions bound the range that is read, by more than leaving out NULLs.
    pub fn narrows(&self) -> bool {
        self.eq_cols > 0 || self.bounds.lower.is_some() || self.bounds.upper.is_some()
    }

    /// The whole of `idx`, with every condition left to test.
    pub(crate) fn whole(idx: &Index, quals: &[BoundExpr]) -> IndexMatch {
        IndexMatch {
            index_oid: idx.oid,
            bounds: IndexBounds::default(),
            conds: Vec::new(),
            columns: Vec::new(),
            tested: Vec::new(),
            matched: Vec::new(),
            remaining: quals.to_vec(),
            unique_point: false,
            eq_cols: 0,
        }
    }
}
