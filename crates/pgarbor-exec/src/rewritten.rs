//! Execution of a statement rewritten by rules: its queries run one after another, each planned after
//! the ones before it, so it sees what they changed (PG `ProcessQuery` over the rewritten list with a
//! command counter increment between queries).
use pgarbor_common::Result;
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_sql::ir::{BoundRewritten, BoundStatement};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::result::ExecResult;

/// The rows of a SELECT that a rule added.
#[derive(Clone, Debug)]
pub struct RuleRows {
    pub desc: Vec<ColumnDesc>,
    pub rows: Vec<Vec<Datum>>,
}

/// Check what the statement as written needs on the relations its rules replaced.
pub fn check_privileges(cx: &ExecContext, rewritten: &BoundRewritten) -> Result<()> {
    rewritten.requires.iter().try_for_each(|need| crate::perm::require(&cx.se, need))
}

pub fn execute(cx: &mut ExecContext, rewritten: &BoundRewritten) -> Result<ExecResult> {
    check_privileges(cx, rewritten)?;
    // Statements that run inside this one keep their rows to themselves.
    let mut shown = cx.stmt.rule_rows.take();
    let returning = rewritten.tag_query.and_then(|i| rewritten.queries.get(i)).is_some_and(|q| q.result_columns().is_some());
    let mut tagged = None;
    let types = cx.se.param_types.clone();
    let values = cx.se.params.clone();
    for (i, stmt) in rewritten.queries.iter().enumerate() {
        let plan = crate::spi::plan(cx, stmt, &types)?;
        let result = crate::spi::execute_bound(cx, stmt, plan.as_ref(), &types, &values)?;
        if rewritten.tag_query == Some(i) {
            tagged = Some(result);
        } else if let Some(shown) = shown.as_mut().filter(|_| !returning && matches!(stmt, BoundStatement::Query(_))) {
            // PG sends them unless the statement returns rows itself (`PORTAL_ONE_RETURNING`).
            let mut rows = result.rows;
            if let Some(mask) = cx.masking().cloned() {
                crate::execute::apply_result_masking(&mask, &result.columns, &mut rows, cx)?;
            }
            shown.push(RuleRows { desc: result.columns, rows });
        }
    }
    cx.stmt.rule_rows = shown;
    Ok(match tagged {
        Some(r) if r.returns_rows => {
            // A rule's RETURNING answers for the original relation's columns, not for the columns of
            // the relation its action writes (which the plan reports).
            let origins = rewritten
                .tag_query
                .and_then(|i| rewritten.queries.get(i))
                .and_then(|q| q.result_columns())
                .unwrap_or_default();
            let mut desc = r.columns;
            for (column, original) in desc.iter_mut().zip(origins) {
                if let Some(o) = original.origin {
                    column.table_oid = o.table;
                    column.column_attnum = o.attnum;
                }
            }
            let mut rows = r.rows;
            if let Some(mask) = cx.masking().cloned() {
                crate::execute::apply_result_masking(&mask, &desc, &mut rows, cx)?;
            }
            // The tag counts only a query of the statement's own command (PG `QueryRewrite`
            // `canSetTag`): a RETURNING list answered by another command reports none.
            let verb = |tag: &str| tag.split(' ').next().map(str::to_owned);
            let tag = if verb(&r.tag) == verb(rewritten.default_tag) { r.tag } else { rewritten.default_tag.to_owned() };
            ExecResult::Rows { desc, rows, tag }
        }
        Some(r) => ExecResult::Command { tag: r.tag },
        None => ExecResult::command(rewritten.default_tag),
    })
}
