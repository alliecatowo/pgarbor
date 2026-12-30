//! Bound expressions: the typed, name-resolved expression tree produced by the binder and consumed
//! (after the `pgarbor-plan` set-refs pass) by the executor. Plain data, fully implemented, frozen (v1).
//!
//! ## Rules every producer and consumer relies on
//! 1. **Every node carries its result type** (`BoundExpr::ty`, a full `TypeId` with typmod). No node
//!    ever has an unresolved `unknown` type except a bare untyped NULL / string literal whose context
//!    gave no type (the binder resolves those to `text` per PG `resolveTargetListUnknowns` before it
//!    returns, except inside `Param` inference which is finalized by `binder::params`).
//! 2. **Implicit coercions are explicit nodes.** `1 + 1.5` binds to `Op(numeric + numeric)` whose left
//!    arg is `Cast(int4 -> numeric, form = Implicit)`. The executor never coerces by itself.
//! 3. **Two phases, one type.** The binder emits `Column` (bind-time variable: query level + range-table
//!    index + attnum). `pgarbor_plan` rewrites every `Column` into `InputRef` (slot in the node's input
//!    row), every correlated outer `Column` into `OuterRef`, every `Aggref`/`WindowFunc` into an
//!    `InputRef` into the aggregate/window node output, and every `SubLink` into `SubPlan`. A plan
//!    handed to the executor contains NONE of `Column`, `SubLink`, `Aggref`, `WindowFunc`, `Grouping`
//!    (they appear inside `AggCall`/`WindowCall` descriptors instead), except `Grouping` with
//!    `mask_slot: Some(..)`. Seeing one at run time is an internal error (`XX000`).
//! 4. Structural equality (`PartialEq`) is used by the planner to match GROUP BY expressions and to
//!    de-duplicate aggregates. Constants compare by `Datum` structural equality.
//! 5. Positions (for error messages) are NOT stored in the tree, with ONE exception: `ColumnRef::pos`
//!    (ignored by equality) so the grouping check can point at the offending column.
//!
//! PG references: `src/include/nodes/primnodes.h` (Var, Const, Param, FuncExpr, OpExpr,
//! ScalarArrayOpExpr, BoolExpr, SubLink, CaseExpr, ArrayExpr, RowExpr, RowCompareExpr, CoalesceExpr,
//! MinMaxExpr, SQLValueFunction, NullTest, BooleanTest, CoerceToDomain, Aggref, WindowFunc,
//! GroupingFunc, SetToDefault).

use pgarbor_common::Oid;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::cast::CastPlan;
use pgarbor_types::{Datum, TypeId};

#[path = "expr_ops.rs"]
mod expr_ops;
pub use expr_ops::*;

/// A typed expression node.
///
/// `PartialEq` IGNORES `collation`, which follows from the rest of the tree.
// CONTRACT
#[derive(Clone, Debug)]
pub struct BoundExpr {
    pub kind: ExprKind,
    /// Result type (typmod included when known, else -1).
    pub ty: TypeId,
    /// Collation of the result (PG `exprCollation`) when it is not code point order: an ICU collation, or
    /// `INDETERMINATE_COLLATION`. 0 for all others. Set by `binder::collation` on complete statements.
    pub collation: Oid,
}

impl PartialEq for BoundExpr {
    fn eq(&self, other: &BoundExpr) -> bool {
        if self.ty != other.ty {
            return false;
        }
        match (&self.kind, &other.kind) {
            // PG `equal()` compares constants by their image: a NaN, alone or inside a point or an
            // array, equals itself.
            #[allow(clippy::eq_op)]
            (ExprKind::Const(a), ExprKind::Const(b)) if a != a => format!("{a:?}") == format!("{b:?}"),
            (a, b) => a == b,
        }
    }
}

/// Reference to a column of a range-table entry (bind time). PG `Var`.
///
/// `PartialEq`/`Eq`/`Hash` IGNORE `pos` (two references to the same column are equal wherever they
/// were written); `pos` exists only so the grouping check can report `42803 column "t.b" must appear
/// in the GROUP BY clause ...` at the offending occurrence (PG `Var.location`).
// CONTRACT
#[derive(Clone, Copy, Debug)]
pub struct ColumnRef {
    /// 0 = the query being bound; n = n-th enclosing query (correlated reference, PG `varlevelsup`).
    pub levels_up: u32,
    /// 1-based index into that query's `range_table`.
    pub rt_index: u32,
    /// 1-based column number inside the range entry; `0` = whole-row reference (`SELECT t FROM t`,
    /// type = the relation's rowtype / `record`); negative = system column (`-1` ctid, `-2` xmin,
    /// `-3` cmin, `-4` xmax, `-5` cmax, `-6` tableoid).
    pub attnum: i16,
    /// 1-based character position of the reference in the query string; `0` = unknown (planner
    /// generated, stored-expression rebinding). Not part of equality.
    pub pos: u32,
}

impl PartialEq for ColumnRef {
    fn eq(&self, other: &ColumnRef) -> bool {
        self.levels_up == other.levels_up && self.rt_index == other.rt_index && self.attnum == other.attnum
    }
}
impl Eq for ColumnRef {}
impl std::hash::Hash for ColumnRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.levels_up.hash(state);
        self.rt_index.hash(state);
        self.attnum.hash(state);
    }
}

/// Plan-time reference to the enclosing query's current row (correlated subplan parameter).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OuterRef {
    /// 0 = the row of the node that evaluates the `SubPlan` (the parameter vector passed in
    /// `SubPlanRef::args`); n = skip n further subplan boundaries.
    pub levels_up: u32,
    /// Index into that parameter vector.
    pub index: u32,
}

/// `COERCE_*` display form of a cast (affects only deparse / EXPLAIN, never evaluation).
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoercionForm {
    /// `x::type` / `CAST(x AS type)` written by the user.
    Explicit,
    /// `type(x)` function-call style.
    ExplicitCall,
    /// inserted by the binder; ruleutils prints only the operand (or a `::` for constants).
    Implicit,
}

/// Reference to a resolved operator.
///
/// `PartialEq` IGNORES `collation`, which follows from the operands.
// CONTRACT
#[derive(Clone, Debug)]
pub struct OpRef {
    /// `pg_operator` OID (builtin < 16384; user operators later).
    pub op: Oid,
    /// Implementing `pg_proc` OID.
    pub proc: Oid,
    /// Operator name as in `pg_operator.oprname` (`"="`, `"~~"`, `"+"`).
    pub name: String,
    pub volatility: Volatility,
    /// The implementing proc is STRICT (NULL in -> NULL out without calling).
    pub strict: bool,
    /// Input collation of this use of the operator, with the values of [`BoundExpr::collation`].
    pub collation: Oid,
}

impl PartialEq for OpRef {
    fn eq(&self, other: &OpRef) -> bool {
        self.op == other.op
            && self.proc == other.proc
            && self.name == other.name
            && self.volatility == other.volatility
            && self.strict == other.strict
    }
}

/// Function call. PG `FuncExpr`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FuncCallExpr {
    /// `pg_proc` OID (builtin < 16384; user functions from the catalog).
    pub func: Oid,
    /// Bare function name (for deparse / EXPLAIN / error context).
    pub name: String,
    /// Arguments in DECLARED parameter order with defaults appended and named-notation resolved;
    /// each already coerced to the declared parameter type. A variadic tail is collected into ONE
    /// `Array` argument unless `variadic_any` (see below).
    pub args: Vec<BoundExpr>,
    /// The call used (or the binder synthesized) the VARIADIC array form: the last arg is an array.
    pub variadic: bool,
    /// Set-returning function (`prorettype` set). Only legal in FROM and the SELECT list.
    pub retset: bool,
    pub volatility: Volatility,
    pub strict: bool,
    /// Display form: `true` when the user wrote a cast-like call (`int4(x)`), printed `x::integer`.
    pub is_cast_call: bool,
    /// PG `COERCE_SQL_SYNTAX` `EXTRACT(field FROM src)` (`date_part`/`extract` with a text field
    /// constant as first arg): deparsed as `EXTRACT(field FROM src)`, not as a function call.
    pub sql_extract: bool,
    /// The call was written in SQL syntax other than the flags around this one (`NORMALIZE`, `TRIM`,
    /// `OVERLAY`, ...; `deparse::sql_syntax`), and prints that way again.
    pub sql_normalize: bool,
    /// PG `COERCE_SQL_SYNTAX` `timezone` written as `ts AT TIME ZONE zone` (args: zone, ts): deparsed in that form.
    pub sql_at_time_zone: bool,
    /// PG `COERCE_SQL_SYNTAX` one-argument `timezone` written as `ts AT LOCAL`: deparsed in that form.
    pub sql_at_local: bool,
    /// The input collation: for a case-mapping function resolved at binding (0 = none, the database
    /// default; `INDETERMINATE_COLLATION` = conflicting implicit collations), for others as in
    /// [`BoundExpr::collation`].
    pub input_collation: Oid,
    /// For pg_column_size, the argument originates from a physically stored table column.
    pub packed_arg: bool,
    /// The `nextval` of an identity column's default (PG `NextValueExpr`): the right to insert
    /// covers it, so the sequence's own privileges are not asked for.
    pub identity_next: bool,
    /// The call as written with `name => value`: how many arguments came by position, then the declared parameter and
    /// name of each named one, in written order. A stored definition prints it that way again.
    pub written_args: Option<Box<WrittenArgs>>,
}

pub type WrittenArgs = (usize, Vec<(usize, String)>);

/// Operator application (unary: 1 arg; binary: 2). PG `OpExpr`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct OpExpr {
    pub op: OpRef,
    pub args: Vec<BoundExpr>,
}

/// AND / OR / NOT. PG `BoolExpr`. `And`/`Or` have >= 2 args (LEFT-nested same-op chains are flattened by
/// the binder), `Not` exactly 1.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoolOp {
    And,
    Or,
    Not,
}

/// Boolean connective node.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BoolExpr {
    pub op: BoolOp,
    pub args: Vec<BoundExpr>,
}

/// `x IS [NOT] NULL`. PG `NullTest`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct NullTest {
    pub arg: BoundExpr,
    /// `true` = IS NULL, `false` = IS NOT NULL.
    pub is_null: bool,
    /// Row-wise semantics for composite arguments: `ROW(1,NULL) IS NULL` is false, `IS NOT NULL` is
    /// "every field non-null" (PG `argisrow`). `false` for scalars.
    pub row_semantics: bool,
}

/// Which `IS [NOT] TRUE|FALSE|UNKNOWN` test.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoolTestKind {
    IsTrue,
    IsNotTrue,
    IsFalse,
    IsNotFalse,
    IsUnknown,
    IsNotUnknown,
}

/// `x IS [NOT] TRUE|FALSE|UNKNOWN`. PG `BooleanTest`. Never returns NULL.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct BooleanTest {
    pub arg: BoundExpr,
    pub test: BoolTestKind,
}

/// `a IS [NOT] DISTINCT FROM b` (PG `DistinctExpr`). Never returns NULL.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct DistinctFrom {
    pub left: BoundExpr,
    pub right: BoundExpr,
    /// The `=` operator for the (coerced, common) operand type.
    pub eq: OpRef,
    /// `true` = IS NOT DISTINCT FROM.
    pub negated: bool,
}

/// One `WHEN cond THEN result` arm.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CaseArm {
    /// Boolean condition. For the simple form `CASE x WHEN v` this is `CaseTestValue = v`.
    pub cond: BoundExpr,
    pub result: BoundExpr,
}

/// CASE expression. PG `CaseExpr`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CaseExpr {
    /// The simple-form operand, evaluated ONCE; `CaseTestValue` nodes inside `arms[*].cond` read it.
    pub arg: Option<Box<BoundExpr>>,
    pub arms: Vec<CaseArm>,
    /// `ELSE`; `None` yields NULL of the result type.
    pub default: Option<Box<BoundExpr>>,
}

/// `NULLIF(a, b)` (PG `NullIfExpr`): NULL when `a = b` else `a`; result type = type of `a`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct NullIfExpr {
    pub left: BoundExpr,
    pub right: BoundExpr,
    pub eq: OpRef,
}

/// GREATEST / LEAST. PG `MinMaxExpr`. NULL arguments are ignored; NULL only when all are NULL.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct MinMaxExpr {
    pub greatest: bool,
    pub args: Vec<BoundExpr>,
}

/// Type conversion. The `CastPlan` was computed at bind time by `pgarbor_types::cast::plan_cast`
/// (steps: relabel / function / via-I/O / array element coercion / typmod enforcement);
/// the executor applies it with `cast::apply_cast`. Result type = `plan.to`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CastExpr {
    pub arg: BoundExpr,
    pub plan: CastPlan,
    pub form: CoercionForm,
}

/// Domain constraint enforcement after the cast to the domain's base type (PG `CoerceToDomain`).
/// The executor looks up NOT NULL / CHECK constraints of `domain` in the catalog snapshot.
///
/// `domain` may also be an array or composite type with a domain somewhere inside: the node then
/// stands for a literal of that type (`'(-1,x)'::comp`), whose parts PG checks in the input function.
/// `arg` already has the type of the node, so nothing is printed for it when deparsing.
///
/// `PartialEq` IGNORES `pos`, like [`ColumnRef`].
// CONTRACT
#[derive(Clone, Debug)]
pub struct CoerceToDomain {
    pub arg: BoundExpr,
    pub domain: Oid,
    pub form: CoercionForm,
    /// Position of the literal, for the container form only (PG reports no position for a plain
    /// domain coercion).
    pub pos: Option<u32>,
}

impl PartialEq for CoerceToDomain {
    fn eq(&self, other: &CoerceToDomain) -> bool {
        self.arg == other.arg && self.domain == other.domain && self.form == other.form
    }
}

/// `expr COLLATE name`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CollateExpr {
    pub arg: BoundExpr,
    pub collation: Oid,
}

/// `ARRAY[a, b, c]` (PG `ArrayExpr`). `ty` is the array type; `elem_type` the element type.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ArrayExpr {
    /// Each element already coerced to `elem_type`. For `multidims`, each element is itself an
    /// `ArrayExpr` of the same dimensions.
    pub elements: Vec<BoundExpr>,
    pub elem_type: Oid,
    pub multidims: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlJsonOp {
    Exists,
    Query,
    Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonWrapper {
    None,
    Conditional,
    Unconditional,
}

/// `behavior ON EMPTY | ON ERROR`.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonBehavior {
    Error,
    Null,
    True,
    False,
    Unknown,
    EmptyArray,
    EmptyObject,
    /// Already coerced to the returning type.
    Default(Box<BoundExpr>),
}

/// An SQL/JSON query function. The node's type is the RETURNING type.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlJsonExpr {
    pub op: SqlJsonOp,
    /// The context item as `jsonb` (`CaseTestValue` for a `JSON_TABLE` column).
    pub context: BoundExpr,
    /// The path as `jsonpath`.
    pub path: BoundExpr,
    pub passing: Vec<(String, BoundExpr)>,
    /// Converts the selected item to the returning type, with its typmod and domain constraints.
    /// It reads `CaseTestValue` of type `coerce_from`.
    pub coercion: Option<BoundExpr>,
    /// Type of the coercion's input: `text`, `jsonb`, or `bool` for EXISTS.
    pub coerce_from: TypeId,
    /// PG `use_json_coercion` of a `JSON_VALUE` or `JSON_TABLE` column whose RETURNING is a domain with
    /// checks: a scalar item reaches the domain as its JSON text, so a boolean reads `true` or `false`.
    pub json_coercion: bool,
    pub wrapper: JsonWrapper,
    pub omit_quotes: bool,
    /// `None` when the clause was not written.
    pub on_empty: Option<JsonBehavior>,
    pub on_error: Option<JsonBehavior>,
    /// Set on `JSON_TABLE` columns, for errors and deparse.
    pub column: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JsonTableColumn {
    Ordinality { name: String },
    /// `format_json` marks `FORMAT JSON` columns; `expr.column` names the column.
    Value { expr: Box<SqlJsonExpr>, ty: TypeId, format_json: bool },
    Nested(Box<JsonTableLevel>),
}

/// One `COLUMNS` list and the path that produces its rows.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonTableLevel {
    /// Canonical jsonpath text.
    pub path: String,
    pub path_name: String,
    pub columns: Vec<JsonTableColumn>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JsonTableExpr {
    pub context: BoundExpr,
    pub passing: Vec<(String, BoundExpr)>,
    pub root: JsonTableLevel,
    /// `ERROR ON ERROR` (the default is `EMPTY`).
    pub error_on_error: Option<JsonBehavior>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsJsonKind {
    Value,
    Scalar,
    Array,
    Object,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IsJsonExpr {
    pub arg: BoundExpr,
    pub negated: bool,
    pub kind: IsJsonKind,
    pub unique_keys: bool,
}

/// The expression variants (module docs).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum ExprKind {
    /// Literal or folded constant (typed NULL = `Const(Datum::Null)` with the NULL's type).
    Const(Datum),
    /// `$n` (1-based). Type in `BoundExpr::ty` (finalized by parameter inference).
    Param(u32),
    /// Bind-time column variable.
    Column(ColumnRef),
    /// Plan-time: slot `n` of the evaluating node's input row (joins: left row ++ right row).
    InputRef(u32),
    /// Plan-time: correlated parameter of a subplan.
    OuterRef(OuterRef),
    FuncCall(Box<FuncCallExpr>),
    Op(Box<OpExpr>),
    Bool(Box<BoolExpr>),
    NullTest(Box<NullTest>),
    BooleanTest(Box<BooleanTest>),
    DistinctFrom(Box<DistinctFrom>),
    Case(Box<CaseExpr>),
    /// Placeholder for the simple-CASE operand inside `CaseArm::cond`.
    CaseTestValue,
    Coalesce(Vec<BoundExpr>),
    NullIf(Box<NullIfExpr>),
    MinMax(Box<MinMaxExpr>),
    Cast(Box<CastExpr>),
    CoerceToDomain(Box<CoerceToDomain>),
    Collate(Box<CollateExpr>),
    Array(Box<ArrayExpr>),
    Row(Box<RowExpr>),
    FieldSelect(Box<FieldSelect>),
    Subscript(Box<SubscriptExpr>),
    SubscriptAssign(Box<SubscriptAssignExpr>),
    FieldAssign(Box<FieldAssignExpr>),
    ScalarArrayOp(Box<ScalarArrayOp>),
    RowCompare(Box<RowCompare>),
    SubLink(Box<SubLink>),
    SubPlan(Box<SubPlanRef>),
    Aggref(Box<Aggref>),
    WindowFunc(Box<WindowFunc>),
    Grouping(Box<GroupingExpr>),
    SqlValue(SqlValueOp),
    /// `JSON_EXISTS` / `JSON_VALUE` / `JSON_QUERY` (amendment sql-sqljson-ir).
    SqlJson(Box<SqlJsonExpr>),
    /// `JSON_TABLE`, the set-returning expression of a function FROM item; yields one record per row.
    JsonTable(Box<JsonTableExpr>),
    /// `x IS [NOT] JSON`
    IsJson(Box<IsJsonExpr>),
    /// `JSON_ARRAY` and the forms of `JSON_OBJECT` no builtin function expresses.
    JsonCtor(Box<JsonCtorExpr>),
    /// An SQL/XML construct (`XMLELEMENT`, `XMLPARSE`, `IS DOCUMENT`, ...).
    Xml(Box<XmlExpr>),
    /// `WHERE CURRENT OF cursor`: whether this row is the one the cursor is on. The arguments are the
    /// cursor's name (a constant or a `refcursor` parameter), then `tableoid` and the row id
    /// (`ctid`, int8) of the target's row.
    CurrentOf(Vec<BoundExpr>),
    /// The `DEFAULT` keyword in INSERT VALUES / UPDATE SET: replaced by the column default during
    /// planning (`pgarbor_plan::dml`). `attnum` is filled by the binder.
    SetToDefault { attnum: i16 },
}

impl BoundExpr {
    pub fn new(kind: ExprKind, ty: TypeId) -> BoundExpr {
        BoundExpr { kind, ty, collation: 0 }
    }
    /// This expression with `collation` as the collation of its result.
    pub fn collated(self, collation: Oid) -> BoundExpr {
        BoundExpr { collation, ..self }
    }
    /// Typed constant.
    pub fn constant(value: Datum, ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(value), ty, collation: 0 }
    }
    /// Typed NULL constant.
    pub fn null(ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Null), ty, collation: 0 }
    }
    pub fn bool_const(v: bool) -> BoundExpr {
        BoundExpr::constant(Datum::Bool(v), TypeId::BOOL)
    }
    pub fn param(index: u32, ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::Param(index), ty, collation: 0 }
    }
    pub fn column(levels_up: u32, rt_index: u32, attnum: i16, ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::Column(ColumnRef { levels_up, rt_index, attnum, pos: 0 }), ty, collation: 0 }
    }
    /// Bind-time column variable with its source position.
    pub fn column_at(levels_up: u32, rt_index: u32, attnum: i16, ty: TypeId, pos: Option<u32>) -> BoundExpr {
        BoundExpr {
            kind: ExprKind::Column(ColumnRef { levels_up, rt_index, attnum, pos: pos.unwrap_or(0) }),
            ty, collation: 0,
        }
    }
    pub fn input_ref(index: u32, ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::InputRef(index), ty, collation: 0 }
    }
    /// `a AND b AND ...`; one arg returns it unchanged; empty returns constant TRUE.
    pub fn and_all(mut args: Vec<BoundExpr>) -> BoundExpr {
        match args.len() {
            0 => BoundExpr::bool_const(true),
            1 => args.remove(0),
            _ => BoundExpr {
                kind: ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args })),
                ty: TypeId::BOOL,
                collation: 0,
            },
        }
    }
    /// `a OR b OR ...`; one arg returns it unchanged; empty returns constant FALSE.
    pub fn or_all(mut args: Vec<BoundExpr>) -> BoundExpr {
        match args.len() {
            0 => BoundExpr::bool_const(false),
            1 => args.remove(0),
            _ => BoundExpr {
                kind: ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Or, args })),
                ty: TypeId::BOOL,
                collation: 0,
            },
        }
    }
    /// `NOT arg`.
    #[allow(clippy::should_implement_trait)] // public API called as `BoundExpr::not(expr)` across crates
    pub fn not(arg: BoundExpr) -> BoundExpr {
        BoundExpr {
            kind: ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::Not, args: vec![arg] })),
            ty: TypeId::BOOL,
            collation: 0,
        }
    }
    pub fn as_const(&self) -> Option<&Datum> {
        match &self.kind {
            ExprKind::Const(d) => Some(d),
            _ => None,
        }
    }
    pub fn is_const(&self) -> bool {
        matches!(self.kind, ExprKind::Const(_))
    }
    pub fn is_null_const(&self) -> bool {
        matches!(self.kind, ExprKind::Const(Datum::Null))
    }
    pub fn is_true_const(&self) -> bool {
        matches!(self.kind, ExprKind::Const(Datum::Bool(true)))
    }
    pub fn is_false_const(&self) -> bool {
        matches!(self.kind, ExprKind::Const(Datum::Bool(false)))
    }
    /// The type of this node.
    pub fn type_id(&self) -> TypeId {
        self.ty
    }

    /// An explicit collation inherited by a string result. CASE obtains its result collation
    /// from the THEN and ELSE expressions; the operand and WHEN tests have separate collations.
    pub fn explicit_result_collation(&self) -> Option<Oid> {
        if let ExprKind::Collate(c) = &self.kind {
            return Some(c.collation);
        }
        if ![pgarbor_types::oids::TEXT, pgarbor_types::oids::VARCHAR, pgarbor_types::oids::BPCHAR,
            pgarbor_types::oids::NAME].contains(&self.ty.oid) {
            return None;
        }
        if let ExprKind::Case(c) = &self.kind {
            return c.arms.iter().find_map(|arm| arm.result.explicit_result_collation())
                .or_else(|| c.default.as_deref().and_then(Self::explicit_result_collation));
        }
        let mut found = None;
        self.for_each_child(&mut |child| found = found.or_else(|| child.explicit_result_collation()));
        found
    }
}
