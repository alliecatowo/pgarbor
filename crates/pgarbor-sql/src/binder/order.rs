//! ORDER BY, DISTINCT / DISTINCT ON, LIMIT / OFFSET / FETCH (SQL-21).
//! PG references: `parse_clause.c` (`transformSortClause`, `transformDistinctClause`,
//! `transformDistinctOnClause`, `findTargetlistEntrySQL92`, `findTargetlistEntrySQL99`,
//! `addTargetToSortList`, `transformLimitClause`, `get_sortgroupref_tle`), `parse_oper.c`
//! (`get_ordering_op_properties`), `analyze.c`.
//!
//! ## ORDER BY item resolution (`bind_order_by`, SELECT blocks)
//! For each `OrderByExpr { expr, options: { asc, nulls_first }, with_fill }`:
//! 1. integer literal `n` -> target entry n (1-based, among NON-junk entries): out of range ->
//!    42P10 `ORDER BY position 3 is not in select list` (`diag::position_not_in_select_list`);
//!    a non-integer constant (`ORDER BY 'a'`, `ORDER BY 1.5`) is 42601 `non-integer constant in ORDER BY`
//!    (same for GROUP BY: `non-integer constant in GROUP BY`; DISTINCT ON: `non-integer constant in DISTINCT ON`).
//! 2. bare identifier (no qualifier): if it matches an OUTPUT column name -> that entry (SQL92 rule,
//!    output names win over input columns in ORDER BY; two outputs with that name ->
//!    42702 `ORDER BY "x" is ambiguous`, unless they are the same expression);
//! 3. otherwise bind the expression (`ExprCtx::order_by()`) and look for a structurally equal target
//!    entry (reuse); if none, append a JUNK target entry — except for `SELECT DISTINCT`, where it is
//!    42P10 `for SELECT DISTINCT, ORDER BY expressions must appear in select list`
//!    (`diag::distinct_order_by`).
//!
//! Direction: `ASC`/default ascending; `DESC`; `USING <op>` (not in sqlparser's PG dialect? if exposed,
//! resolve `<`/`>`-family operator and store `using_op`); default null ordering: `NULLS LAST` for ASC,
//! `NULLS FIRST` for DESC unless explicit. Ordering requires an ordering operator: type without
//! `<` -> 42883 `could not identify an ordering operator for type X`. Duplicate keys are kept
//! (PG removes redundant ones later; keep the first occurrence and drop later duplicates of the same
//! (index, direction)).
//! Positions for errors: the item expression start.
//!
//! ## DISTINCT ([`bind_distinct`])
//! `Distinct::Distinct` -> `DistinctSpec::All` (needs an equality operator on every output column;
//! 42883 `could not identify an equality operator for type X`); `Distinct::On(exprs)` -> each expression
//! resolved like an ORDER BY item (ordinal, output name, expression -> maybe junk entry); the DISTINCT ON
//! expressions must match the LEFTMOST ORDER BY expressions: 42P10 `SELECT DISTINCT ON expressions must
//! match initial ORDER BY expressions` (`diag::distinct_on_mismatch`). When ORDER BY is absent the
//! DISTINCT ON keys become the sort keys (planner). The distinct step runs BEFORE sort-key resolution
//! in PG (`transformDistinctOnClause` after `transformSortClause`); implement accordingly.
//!
//! ## Set operation / VALUES ORDER BY ([`bind_order_by_output`])
//! Only output-column references: ordinal or bare/qualified output name; any other expression ->
//! 0A000 `invalid UNION/INTERSECT/EXCEPT ORDER BY clause` DETAIL `Only result column names can be used,
//! not expressions or functions.` HINT `Add the expression/function to every SELECT, or move the UNION into
//! a FROM clause.` (`diag::setop_order_by_expression`).
//!
//! ## LIMIT / OFFSET / FETCH ([`bind_limit_clause`])
//! `LimitClause::LimitOffset { limit, offset, .. }`, `Query::fetch: Fetch { with_ties, percent, quantity }`.
//! Expressions bound with `ExprCtx::limit()` (no columns/aggregates: 42803/42P10 `argument of LIMIT must
//! not contain variables`), coerced to `int8` (`coerce_to_specific(.., "LIMIT")`; `OFFSET` -> "OFFSET";
//! `FETCH` -> "FETCH"). `LIMIT ALL` / `LIMIT NULL` = no limit. A negative value is NOT a bind-time error:
//! PG raises 2201W `LIMIT must not be negative` / 2201X `OFFSET must not be negative` (`diag::negative_limit`,
//! no position) when the executor starts the node, even for constants (oracle: `select 1 limit -1`). `FETCH FIRST n ROWS
//! ONLY|WITH TIES`: `FETCH FIRST ROW ONLY` = 1; `percent` -> 0A000; `FETCH` together with `LIMIT` -> 42601 `syntax error at or near "fetch"` (oracle). Returns
//! `(limit, offset, with_ties)`.
use pgarbor_common::Result;
use sqlparser::ast::{Distinct, Expr, OrderByExpr, SelectItem};

use super::context::Binder;
use crate::diag;
use crate::ir::{DistinctSpec, OutputColumn, SortKey, TargetEntry};

#[path = "order_collation.rs"]
mod order_collation;
pub use order_collation::check_setop_sort_collations;
pub(super) use order_collation::{
    call_input_collation, check_ctas_collations, check_recursive_column_collation,
    check_setop_column_collation, check_sort_entry_collation, output_collations,
    table_expr_collation,
};

#[path = "order_limit.rs"]
mod order_limit;
pub use order_limit::{bind_limit_clause, check_setop_order_qualifiers};
pub(super) use order_limit::require_equality_op;
use order_limit::{
    check_distinct_on_prefix, check_equality_op, int_constant, make_sort_key, non_integer_constant,
    output_index_for_name, push_sort_key, resolve_sort_item, sort_type_of, strip_nested,
};

/// Integer-constant view of a sort / distinct item (PG `A_Const` with `Integer` or non-`Integer` value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntConst {
    /// An `Integer` node (int4 range, sign folded in).
    Integer(i64),
    /// A constant that is not an `Integer` node (string, NULL, boolean, decimal, out-of-int4 integer).
    NonInteger,
}

/// ORDER BY of a SELECT block (module docs). May append junk entries to `target_list`.
/// `distinct` is the block's DISTINCT spec (`DistinctSpec::All` forbids junk entries).
pub fn bind_order_by(
    b: &mut Binder,
    order_by: &[OrderByExpr],
    target_list: &mut Vec<TargetEntry>,
    distinct: &DistinctSpec,
) -> Result<Vec<SortKey>> {
    let allow_junk = !matches!(distinct, DistinctSpec::All);
    let mut keys: Vec<SortKey> = Vec::with_capacity(order_by.len());
    for item in order_by {
        let pos = b.pos(&item.expr);
        if item.with_fill.is_some() {
            return Err(diag::unsupported_construct("ORDER BY ... WITH FILL", pos));
        }
        let idx = resolve_sort_item(b, &item.expr, target_list, "ORDER BY", allow_junk)?;
        let ty = sort_type_of(b, target_list, idx, pos)?;
        if let Some(entry) = target_list.get(idx) {
            check_sort_entry_collation(b, &entry.expr, &item.expr)?;
        }
        let key = make_sort_key(b, idx, ty, item, pos)?;
        push_sort_key(&mut keys, key);
    }
    Ok(keys)
}

/// DISTINCT / DISTINCT ON (module docs). `sort_keys` are the already bound ORDER BY keys (for the
/// prefix check). May append junk entries for DISTINCT ON expressions.
pub fn bind_distinct(
    b: &mut Binder,
    distinct: Option<&Distinct>,
    projection: &[SelectItem],
    target_list: &mut Vec<TargetEntry>,
    sort_keys: &[SortKey],
) -> Result<DistinctSpec> {
    match distinct {
        None | Some(Distinct::All) => Ok(DistinctSpec::None),
        Some(Distinct::Distinct) => {
            if !target_list.iter().any(|t| !t.junk) {
                return Err(diag::syntax("SELECT DISTINCT must have at least one column", None));
            }
            for i in 0..target_list.len() {
                if target_list[i].junk {
                    continue;
                }
                // Without a `*`, output columns map one to one onto the written expressions.
                let exprs: Option<Vec<&Expr>> = projection
                    .iter()
                    .map(|item| match item {
                        SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => Some(e),
                        _ => None,
                    })
                    .collect();
                let pos = exprs.and_then(|es| es.get(i).and_then(|e| b.pos(*e)));
                let ty = sort_type_of(b, target_list, i, pos)?;
                check_equality_op(b, ty, pos)?;
            }
            Ok(DistinctSpec::All)
        }
        Some(Distinct::On(exprs)) => {
            let mut on: Vec<usize> = Vec::with_capacity(exprs.len());
            let mut on_pos: Vec<Option<u32>> = Vec::with_capacity(exprs.len());
            for e in exprs {
                let pos = b.pos(e);
                let idx = resolve_sort_item(b, e, target_list, "DISTINCT ON", true)?;
                let ty = sort_type_of(b, target_list, idx, pos)?;
                check_equality_op(b, ty, pos)?;
                on.push(idx);
                on_pos.push(pos);
            }
            let sort_targets: Vec<usize> = sort_keys.iter().map(|k| k.target_idx).collect();
            if let Err(j) = check_distinct_on_prefix(&on, &sort_targets) {
                return Err(diag::distinct_on_mismatch(on_pos[j]));
            }
            let mut result: Vec<usize> = Vec::with_capacity(on.len());
            for &idx in &on {
                if !result.contains(&idx) {
                    result.push(idx);
                }
            }
            Ok(DistinctSpec::On(result))
        }
    }
}

/// ORDER BY for VALUES / set-operation bodies (module docs). `leaves` are the output columns of
/// each set-operation leaf in left-to-right order (empty for VALUES); PG resolves an unknown name
/// against those leaves' range-table entries (`*SELECT* N`) to explain why it cannot be used.
pub fn bind_order_by_output(
    b: &mut Binder,
    order_by: &[OrderByExpr],
    output: &[OutputColumn],
    leaves: &[&[OutputColumn]],
) -> Result<Vec<SortKey>> {
    let mut keys: Vec<SortKey> = Vec::with_capacity(order_by.len());
    for item in order_by {
        let pos = b.pos(&item.expr);
        if item.with_fill.is_some() {
            return Err(diag::unsupported_construct("ORDER BY ... WITH FILL", pos));
        }
        let inner = strip_nested(&item.expr);
        let idx: usize = match int_constant(inner) {
            Some(IntConst::Integer(n)) => {
                if n >= 1 && (n as usize) <= output.len() {
                    (n - 1) as usize
                } else {
                    return Err(diag::position_not_in_select_list("ORDER BY", n, b.pos(inner)));
                }
            }
            Some(IntConst::NonInteger) => return Err(non_integer_constant("ORDER BY", b.pos(inner))),
            None => output_index_for_name(b, inner, output, leaves, pos)?,
        };
        let ty = output[idx].ty;
        let key = make_sort_key(b, idx, ty, item, pos)?;
        push_sort_key(&mut keys, key);
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::order_collation::{merge_collation, CollState};
    use super::order_limit::{
        invalid_ordering_op, no_equality_op, no_ordering_op, nulls_first_for, parse_int_text,
        setop_missing_column, with_ties_null_error,
    };
    use pgarbor_common::{Oid, SqlState};
    use pgarbor_types::{oids, TypeId};
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    fn parse_expr_text(sql: &str) -> Expr {
        let dialect = PostgreSqlDialect {};
        Parser::new(&dialect).try_with_sql(sql).expect("test SQL parses").parse_expr().expect("test expr parses")
    }

    #[test]
    fn integer_constants() {
        assert_eq!(int_constant(&parse_expr_text("3")), Some(IntConst::Integer(3)));
        assert_eq!(int_constant(&parse_expr_text("-1")), Some(IntConst::Integer(-1)));
        assert_eq!(int_constant(&parse_expr_text("-2147483648")), Some(IntConst::Integer(-2147483648)));
        assert_eq!(int_constant(&parse_expr_text("2147483648")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("'a'")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("1.5")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("NULL")), Some(IntConst::NonInteger));
        assert_eq!(int_constant(&parse_expr_text("$1")), None);
        assert_eq!(int_constant(&parse_expr_text("a")), None);
        assert_eq!(int_constant(strip_nested(&parse_expr_text("(2)"))), Some(IntConst::Integer(2)));
    }

    #[test]
    fn default_null_ordering() {
        assert!(!nulls_first_for(None, false));
        assert!(nulls_first_for(None, true));
        assert!(!nulls_first_for(Some(false), true));
        assert!(nulls_first_for(Some(true), false));
    }

    #[test]
    fn distinct_on_prefix_rule() {
        assert_eq!(check_distinct_on_prefix(&[0], &[]), Ok(()));
        assert_eq!(check_distinct_on_prefix(&[0], &[0, 1]), Ok(()));
        assert_eq!(check_distinct_on_prefix(&[0], &[1, 0]), Err(0));
        assert_eq!(check_distinct_on_prefix(&[0, 1], &[0]), Ok(()));
        assert_eq!(check_distinct_on_prefix(&[0], &[1]), Err(0));
        assert_eq!(check_distinct_on_prefix(&[2, 0], &[2, 0]), Ok(()));
    }

    #[test]
    fn error_texts() {
        let e = no_ordering_op("json".to_string(), Some(9));
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "could not identify an ordering operator for type json");
        assert_eq!(e.hint.as_deref(), Some("Use an explicit ordering operator or modify the query."));
        assert_eq!(e.position, Some(9));

        let e = no_equality_op("json".to_string(), None);
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION);
        assert_eq!(e.message, "could not identify an equality operator for type json");

        let e = invalid_ordering_op("~~", None);
        assert_eq!(e.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(e.message, "operator ~~ is not a valid ordering operator");

        assert_eq!(non_integer_constant("ORDER BY", Some(10)).message, "non-integer constant in ORDER BY");
        assert_eq!(non_integer_constant("DISTINCT ON", None).message, "non-integer constant in DISTINCT ON");
        assert_eq!(
            diag::position_not_in_select_list("ORDER BY", 3, None).message,
            "ORDER BY position 3 is not in select list"
        );
        assert_eq!(
            with_ties_null_error().message,
            "row count cannot be null in FETCH FIRST ... WITH TIES clause"
        );
        assert_eq!(parse_int_text("7", false), IntConst::Integer(7));
        assert_eq!(parse_int_text("1_000", false), IntConst::Integer(1000));
    }

    #[test]
    fn merge_collation_follows_pg_strength_rules() {
        const C: Oid = 950;
        const POSIX: Oid = 951;
        let def = CollState::Implicit(oids::DEFAULT_COLLATION);
        // Two different non-default implicit collations conflict (PG COLLATE_CONFLICT).
        assert_eq!(merge_collation(CollState::Implicit(C), CollState::Implicit(POSIX)), CollState::Conflict);
        // Non-default implicit beats the default collation.
        assert_eq!(merge_collation(def, CollState::Implicit(C)), CollState::Implicit(C));
        // An explicit COLLATE on one arm resolves the conflict.
        assert_eq!(
            merge_collation(CollState::Conflict, CollState::Explicit(C)),
            CollState::Explicit(C)
        );
        assert_eq!(merge_collation(CollState::Implicit(C), CollState::Nothing), CollState::Implicit(C));
    }

    /// PG `errorMissingColumn` over the set-operation leaves: the name is in leaf 2 only.
    #[test]
    fn setop_missing_column_detail_names_the_leaf_holding_it() {
        let col = |name: &str| OutputColumn { name: name.to_string(), ty: TypeId::INT8, origin: None };
        let (left, right) = ([col("q1")], [col("q2")]);
        let leaves: Vec<&[OutputColumn]> = vec![&left, &right];
        let e = setop_missing_column("q2", &leaves, None);
        assert_eq!(e.message, "column \"q2\" does not exist");
        assert_eq!(
            e.detail.as_deref(),
            Some("There is a column named \"q2\" in table \"*SELECT* 2\", but it cannot be referenced from this part of the query.")
        );
        assert_eq!(e.hint, None);
        let plain = setop_missing_column("zz", &leaves, None);
        assert_eq!(plain.detail, None);
    }
}
