//! What a user's function says to the planner through `SUPPORT` (PG `nodes/supportnodes.h`): the C test
//! library's `test_support_func` (`src/test/regress/regress.c`), which answers `SupportRequestRows`,
//! `SupportRequestSelectivity`, `SupportRequestJoinSelectivity` and `SupportRequestCost`. The builtin
//! support functions are matched by their C symbol where their requests are answered (`func_rows`).
use pgarbor_catalog::builtin::LANG_C;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
use pgarbor_types::catalog_data::Volatility;

const INT4_EQ_OPERATOR: Oid = 96;
const INT4_EQ_PROC: Oid = 65;

/// True if function `support` is the test library's support function.
pub(crate) fn is_test_support(env: &CatalogEnv, support: Oid) -> bool {
    support != 0
        && env.snapshot().function(support).is_some_and(|f| f.language == LANG_C && f.body == "test_support_func")
}

/// Whether `func` is a user function whose support function is the test library's.
pub(crate) fn has_test_support(env: &CatalogEnv, func: Oid) -> bool {
    env.snapshot().function(func).is_some_and(|f| is_test_support(env, f.support))
}

/// The clause whose selectivity the support function gives for a call used as a condition:
/// `test_support_func` answers with that of `int4eq` over the call's arguments.
pub(crate) fn as_operator(env: &CatalogEnv, e: &BoundExpr) -> Option<BoundExpr> {
    let ExprKind::FuncCall(f) = &e.kind else { return None };
    if f.args.len() != 2 || !has_test_support(env, f.func) {
        return None;
    }
    let op = OpRef {
        op: INT4_EQ_OPERATOR,
        proc: INT4_EQ_PROC,
        name: "=".into(),
        volatility: Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    Some(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op, args: f.args.clone() })), e.ty))
}
