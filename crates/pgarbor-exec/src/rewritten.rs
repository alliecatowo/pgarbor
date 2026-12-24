//! Execution of a statement rewritten by rules: its queries run one after another, each planned after
//! the ones before it, so it sees what they changed (PG `ProcessQuery` over the rewritten list with a
//! command counter increment between queries).
use pgarbor_common::Result;
use pgarbor_sql::ir::BoundRewritten;

use crate::context::ExecContext;
use crate::result::ExecResult;

/// Check what the statement as written needs on the relations its rules replaced.
pub fn check_privileges(cx: &ExecContext, rewritten: &BoundRewritten) -> Result<()> {
    rewritten.requires.iter().try_for_each(|need| crate::perm::require(&cx.se, need))
}

pub fn execute(cx: &mut ExecContext, rewritten: &BoundRewritten) -> Result<ExecResult> {
    check_privileges(cx, rewritten)?;
    let mut tagged = None;
    let types = cx.se.param_types.clone();
    let values = cx.se.params.clone();
    for (i, stmt) in rewritten.queries.iter().enumerate() {
        let plan = crate::spi::plan(cx, stmt, &types)?;
        let result = crate::spi::execute_bound(cx, stmt, plan.as_ref(), &types, &values)?;
        if rewritten.tag_query == Some(i) {
            tagged = Some(result);
        }
    }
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
            // The tag counts only a query of the statement's own command (PG `QueryRewrite`
            // `canSetTag`): a RETURNING list answered by another command reports none.
            let verb = |tag: &str| tag.split(' ').next().map(str::to_owned);
            let tag = if verb(&r.tag) == verb(rewritten.default_tag) { r.tag } else { rewritten.default_tag.to_owned() };
            ExecResult::Rows { desc, rows: r.rows, tag }
        }
        Some(r) => ExecResult::Command { tag: r.tag },
        None => ExecResult::command(rewritten.default_tag),
    })
}
