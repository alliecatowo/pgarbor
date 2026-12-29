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
use std::sync::Arc;

use pgarbor_common::Oid;
use pgarbor_types::catalog_data::{AggKind, Volatility};
use pgarbor_types::cast::CastPlan;
use pgarbor_types::{Datum, TypeId};

use super::query::BoundQuery;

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

/// Which SQL/XML construct an [`XmlExpr`] is, with its keywords and labels.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum XmlOp {
    /// `XMLELEMENT`: the first `attributes.len()` arguments are attribute values, the rest content.
    Element { name: String, attributes: Vec<String> },
    /// `XMLFOREST`: one element per argument.
    Forest { names: Vec<String> },
    Concat,
    /// `XMLPI`: the optional argument is the content.
    Pi { target: String },
    /// `XMLROOT`: the value, then the version unless `NO VALUE`.
    Root { standalone: pgarbor_types::xml::Standalone },
    Parse { document: bool, preserve_whitespace: bool },
    /// `XMLSERIALIZE`; the node's type is the target type.
    Serialize { document: bool, indent: bool },
    IsDocument { negated: bool },
    /// `XMLTABLE`: the arguments are the namespace URIs, the row path, the document, then each
    /// column's path and default where it has one.
    Table { namespaces: Vec<String>, columns: Vec<XmlColumn> },
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct XmlColumn {
    pub name: String,
    pub ty: TypeId,
    /// `FOR ORDINALITY`.
    pub ordinality: bool,
    pub not_null: bool,
    pub has_path: bool,
    pub has_default: bool,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct XmlExpr {
    pub op: XmlOp,
    pub args: Vec<BoundExpr>,
}

/// Which SQL/JSON constructor a [`JsonCtorExpr`] is.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonCtorKind {
    /// `JSON_ARRAYAGG` or `JSON_OBJECTAGG` around the one argument, its `Aggref` or `WindowFunc` (PG `JSCTOR_JSON_ARRAYAGG`,
    /// `JSCTOR_JSON_OBJECTAGG`): computed where the expression is, over the value of the aggregate below.
    Agg(JsonAgg),
    /// `JSON_OBJECT`: `args` alternate keys and values.
    Object,
    /// `JSON_ARRAY(value, ..)`.
    Array,
    /// `JSON(x [WITH UNIQUE KEYS])`.
    Parse,
    /// `JSON_SCALAR(x)`.
    Scalar,
    /// `JSON_SERIALIZE(x)`, returning `text` or `bytea`.
    Serialize,
    /// A value read as json text (`value [FORMAT JSON [ENCODING UTFn]]`, or the conversion that
    /// `JSON()` and `JSON_SERIALIZE` imply); `explicit` says that the clause was written.
    Format { explicit: bool, encoding: Option<u8> },
    /// The UTF-8 bytes of a constructor's json, for its `RETURNING bytea`.
    Encode,
    /// A constructor converted to its `RETURNING` type: the one argument holds the conversion.
    Output,
}

// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct JsonCtorExpr {
    pub kind: JsonCtorKind,
    pub args: Vec<BoundExpr>,
    pub absent_on_null: bool,
    pub unique_keys: bool,
}

/// `ROW(a, b)` / `(a, b)` / composite construction. `ty` is `record` (oid 2249) or the composite
/// type the row was coerced to.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct RowExpr {
    pub args: Vec<BoundExpr>,
    /// Field names (`f1`, `f2`, ... for anonymous records; the composite's attribute names after
    /// coercion to a named type).
    pub names: Vec<String>,
    /// The row was written with an explicit cast to the named composite type, which deparses as
    /// `ROW(...)::type` (PG `RowExpr.row_format` = `COERCE_EXPLICIT_CAST`).
    pub explicit_cast: bool,
    /// The row is the whole row of the aliased join of this name, which deparses as `alias.*`.
    pub join_alias: Option<String>,
    /// The version the named composite type had when the row was coerced to it, which the row it makes gets
    /// even if the type is altered before it is evaluated. `None`: that at evaluation.
    pub version: Option<u64>,
}

/// `(composite).field` (PG `FieldSelect`). `ty` is the field type.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FieldSelect {
    pub arg: BoundExpr,
    /// 1-based field number inside the composite (for `record` values produced by `ROW`, the
    /// position).
    pub field: i16,
    pub field_name: String,
}

/// One subscript position `[lower:upper]` or `[idx]` (then `upper` is `None`, `lower` holds idx and
/// the parent `SubscriptExpr::is_slice` is false).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptItem {
    pub lower: Option<BoundExpr>,
    pub upper: Option<BoundExpr>,
}

/// `arr[i]`, `arr[i][j]`, `arr[lo:hi]` (PG `SubscriptingRef`). All index expressions are int4.
/// `ty` = element type for plain subscripts, the array type for slices. Out-of-range -> NULL.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptExpr {
    pub array: BoundExpr,
    pub subscripts: Vec<SubscriptItem>,
    pub is_slice: bool,
}

/// `container[subs] = value` (PG `SubscriptingRef` with `refassgnexpr`): `container` with one element
/// or slice replaced. `ty` = the container's base type. A NULL array container is an empty array.
/// Fixed-length geometric containers are updated in place (UPDATE only). `is_slice` makes every item a
/// `[lower:upper]` range (an index then reads `[1:idx]` in `lower`); a written bound that is NULL is an error.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SubscriptAssignExpr {
    pub container: BoundExpr,
    pub subscripts: Vec<SubscriptItem>,
    pub is_slice: bool,
    /// The value is another assignment whose container is the old selected element.
    pub nested: bool,
    pub value: BoundExpr,
}

/// `container.field = value` (PG `FieldStore`): `container` (a composite value, or NULL, which reads as
/// a row of NULL fields) with one field replaced. `field` is the 1-based attribute number.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct FieldAssignExpr {
    pub container: BoundExpr,
    pub field: i16,
    pub field_name: String,
    /// The value is another assignment whose container is the old selected field.
    pub nested: bool,
    pub value: BoundExpr,
}

/// `left op ANY|ALL (array)` (PG `ScalarArrayOpExpr`). `x IN (1,2,3)` binds to
/// `ScalarArrayOp{ use_or: true, op: "=", right: ArrayExpr[1,2,3] }`; `x NOT IN (...)` to
/// `ScalarArrayOp{ use_or: false, op: "<>" }`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ScalarArrayOp {
    pub op: OpRef,
    /// `true` = ANY/SOME (OR semantics), `false` = ALL (AND semantics).
    pub use_or: bool,
    pub left: BoundExpr,
    /// The array operand (type is an array whose element type equals the operator's right type).
    pub right: BoundExpr,
}

/// Comparison kind of a row comparison.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowCompareKind {
    Lt,
    Le,
    Gt,
    Ge,
}

/// `(a1, a2) < (b1, b2)` lexicographic comparison (PG `RowCompareExpr`). `=`/`<>` on rows are
/// expanded into AND/OR chains by the binder and never produce this node.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct RowCompare {
    pub kind: RowCompareKind,
    pub left: Vec<BoundExpr>,
    pub right: Vec<BoundExpr>,
    /// Per-column comparison operators: `=` for the leading columns, `kind`'s operator for the last
    /// decisive pair; one `OpRef` per column pair, the `<`/`<=`/`>`/`>=` operator of that column's type.
    pub ops: Vec<OpRef>,
    /// Per-column `=` operators.
    pub eq_ops: Vec<OpRef>,
}

/// Kind of a subquery expression. PG `SubLinkType`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubLinkKind {
    /// `EXISTS (select)`; result boolean.
    Exists,
    /// `test op ANY (select)` and `test IN (select)`; boolean (three-valued).
    Any,
    /// `test op ALL (select)`.
    All,
    /// `(select single_column)` scalar subquery: NULL if no rows, 21000 `more than one row
    /// returned by a subquery used as an expression` if more than one.
    Scalar,
    /// `ARRAY(select single_column)`.
    Array,
    /// `(select a, b)` used as a row (`(x,y) = (select a,b)`); PG `ROWCOMPARE_SUBLINK`/`MULTIEXPR`.
    Row,
}

/// Subquery expression (bind time). Replaced by `SubPlan` in the physical plan.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SubLink {
    pub kind: SubLinkKind,
    /// Left operand of ANY/ALL (a `Row` for multi-column tests).
    pub test: Option<Box<BoundExpr>>,
    /// One comparison operator per tested column (`=` for IN). Empty for other kinds.
    pub ops: Vec<OpRef>,
    /// Per-column `=` operators of an ordering comparison of rows (`(a, b) < ANY (select)`), which PG
    /// decides at the first unequal column. Empty otherwise: `=` tests all columns, `<>` any column.
    pub eq_ops: Vec<OpRef>,
    /// Shared: the planner keeps output expressions in several places at every nesting level.
    pub subquery: Arc<BoundQuery>,
}

/// Plan-time form of a subquery expression (module docs rule 3).
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SubPlanRef {
    /// Index into `PhysicalPlan::subplans`.
    pub plan_id: u32,
    pub kind: SubLinkKind,
    /// ANY/ALL test expression, in terms of the evaluating node's input row.
    pub test: Option<Box<BoundExpr>>,
    pub ops: Vec<OpRef>,
    /// See [`SubLink::eq_ops`].
    pub eq_ops: Vec<OpRef>,
    /// Values for the subplan's `OuterRef{levels_up: 0, index: i}` parameters, evaluated in the
    /// evaluating node's input row for every probe (correlation). Empty for uncorrelated subplans
    /// (executed once and cached).
    pub args: Vec<BoundExpr>,
    /// Hashed ANY subplan (uncorrelated `x IN (select ...)`): build a hash table once.
    pub use_hash: bool,
    /// PG `SubPlan::unknownEqFalse`: treat UNKNOWN (NULL) probe results as FALSE (used when a
    /// simple `EXISTS` is converted to a hashed `ANY` subplan outside top-level quals).
    pub unknown_eq_false: bool,
}

/// One aggregate-ORDER-BY / WITHIN GROUP / window ORDER BY key.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct SortExpr {
    pub expr: BoundExpr,
    pub descending: bool,
    pub nulls_first: bool,
    /// `ORDER BY x USING <op>`: the ordering operator, else the type's default `<` / `>`.
    pub using_op: Option<OpRef>,
}

/// Aggregate call. PG `Aggref`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct Aggref {
    /// `pg_aggregate.aggfnoid` (= `pg_proc` OID).
    pub agg: Oid,
    pub name: String,
    /// Aggregated arguments (declared types; `count(*)` has none and `star` set).
    pub args: Vec<BoundExpr>,
    /// Direct arguments of ordered-set / hypothetical-set aggregates (`percentile_cont(0.5)`).
    pub direct_args: Vec<BoundExpr>,
    pub kind: AggKind,
    pub distinct: bool,
    pub filter: Option<Box<BoundExpr>>,
    /// `agg(x ORDER BY ...)` for normal aggregates; `WITHIN GROUP (ORDER BY ...)` for ordered-set.
    pub order_by: Vec<SortExpr>,
    pub star: bool,
    pub variadic: bool,
    /// Query level that evaluates the aggregate (PG `agglevelsup`): `0` = the query where it is
    /// written; `1` = it only references outer-query variables, so the enclosing query computes it.
    pub levels_up: u32,
}

/// The clauses of `JSON_ARRAYAGG` and `JSON_OBJECTAGG` ([`JsonCtorKind::Agg`]), which the aggregate function carries out.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonAgg {
    pub object: bool,
    pub absent_on_null: bool,
    pub unique_keys: bool,
    /// The `RETURNING` type, which deparse shows.
    pub returning: TypeId,
}

/// Window function call (aggregate used as window function included). PG `WindowFunc`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFunc {
    pub func: Oid,
    pub name: String,
    pub args: Vec<BoundExpr>,
    /// The function is an aggregate (`sum(x) OVER ...`) rather than a pure window function.
    pub is_agg: bool,
    pub star: bool,
    pub distinct: bool,
    /// Called with explicit `VARIADIC` argument keyword.
    pub variadic: bool,
    pub filter: Option<Box<BoundExpr>>,
    /// `IGNORE NULLS` (accepted by the parser; PG 18 rejects it for most functions with 0A000).
    pub ignore_nulls: bool,
    /// Index into `BoundSelect::windows`.
    pub window: usize,
}

/// `GROUPING(a, b)`: bitmask of which arguments are NOT grouped in the current grouping set
/// (bit for the LAST argument is the least significant: `GROUPING(a,b)` = 2*[a not grouped] +
/// [b not grouped]). Result `int4`.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct GroupingExpr {
    /// Indexes into `GroupBy::exprs` of the (validated) arguments (bind time) / into the
    /// `Aggregate` node's `group_keys` (plan time: setrefs translates them).
    pub args: Vec<usize>,
    /// Argument expressions parallel to `args` (owned per `GROUPING(...)` occurrence, matching PG
    /// `GroupingFunc.args`), so sub-links inside `GROUPING(...)` receive their own `SubPlan` IDs
    /// for EXPLAIN without disturbing runtime mask evaluation. Empty for the internal mask sentinel.
    pub exprs: Vec<BoundExpr>,
    /// Plan time only: input slot holding the `Aggregate` node's grouping mask column (`int8`; bit
    /// `k` set = group key `k` is NOT part of the current grouping set). `None` at bind time. The
    /// executor evaluates `GROUPING` from this slot; it is the only bind-time node kind that may
    /// remain in an executable plan.
    pub mask_slot: Option<u32>,
    /// PG `agglevelsup`: the query level, counted outwards, whose grouping sets the arguments belong to.
    pub levels_up: u32,
}

/// Parameterless SQL-standard value functions. PG `SQLValueFunction`.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlValueOp {
    CurrentDate,
    CurrentTime,
    CurrentTimestamp,
    LocalTime,
    LocalTimestamp,
    CurrentRole,
    CurrentUser,
    SessionUser,
    User,
    CurrentCatalog,
    CurrentSchema,
    /// A column a stored view reads that has since been dropped (`has` is `None`) or given the type `has`.
    /// Evaluating it is PostgreSQL's error from `CheckVarSlotCompatibility`.
    LostColumn { rt_index: u32, levels_up: u32, attnum: i16, has: Option<Oid>, expected: Oid },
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
