//! CREATE / ALTER / DROP POLICY and CREATE / ALTER / DROP RULE execution through the catalog writer
//! (amendment pgarbor-exec-merge-wco-rls).
use pgarbor_common::Result;
use pgarbor_sql::ir::{PolicyStmt, RuleStmt};

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::result::ExecResult;

/// One policy statement.
pub fn exec_policy(cx: &mut ExecContext, p: &PolicyStmt) -> Result<ExecResult> {
    let tag = match p {
        PolicyStmt::Create(_) => "CREATE POLICY",
        PolicyStmt::Alter { .. } | PolicyStmt::Rename { .. } => "ALTER POLICY",
        PolicyStmt::Drop { .. } => "DROP POLICY",
    };
    // PG `CreatePolicy`, `AlterPolicy`, `rename_policy`: writers of the table wait, and obey it afterwards. A DROP
    // IF EXISTS of a policy the table lacks locks nothing.
    let table = match p {
        PolicyStmt::Create(spec) => Some(spec.table),
        PolicyStmt::Alter { table, .. } | PolicyStmt::Rename { table, .. } => Some(*table),
        PolicyStmt::Drop { table, name, .. } => {
            let relation = cx.se.env.snapshot().relation(*table);
            relation.is_some_and(|r| r.policies.iter().any(|p| p.name == *name)).then_some(*table)
        }
    };
    if let Some(table) = table {
        crate::rel_locks::lock_relation(cx, table, pgarbor_core::locks::LockMode::AccessExclusive)?;
    }
    run_ddl(cx, |ddl| match p {
        PolicyStmt::Create(spec) => ddl.create_policy(spec),
        PolicyStmt::Alter { table, name, changes } => ddl.alter_policy(*table, name, changes),
        PolicyStmt::Rename { table, name, new_name } => ddl.rename_policy(*table, name, new_name),
        PolicyStmt::Drop { table, name, missing_ok } => ddl.drop_policy(*table, name, *missing_ok),
    })?;
    Ok(ExecResult::command(tag))
}

/// One rule statement.
pub fn exec_rule(cx: &mut ExecContext, r: &RuleStmt) -> Result<ExecResult> {
    let tag = match r {
        RuleStmt::Create { .. } | RuleStmt::ReplaceViewQuery { .. } => "CREATE RULE",
        RuleStmt::Rename { .. } => "ALTER RULE",
        RuleStmt::Drop { .. } => "DROP RULE",
    };
    // PG `DefineQueryRewrite` / `RenameRewriteRule` / rule removal lock the relation exclusively.
    let relation = match r {
        RuleStmt::Create { table, .. } | RuleStmt::Rename { table, .. } | RuleStmt::Drop { table, .. } => *table,
        RuleStmt::ReplaceViewQuery { view, .. } => *view,
    };
    crate::rel_locks::lock_relation(cx, relation, pgarbor_core::locks::LockMode::AccessExclusive)?;
    run_ddl(cx, |ddl| match r {
        RuleStmt::Create { table, rule, or_replace } => ddl.create_rule(*table, (**rule).clone(), *or_replace),
        RuleStmt::ReplaceViewQuery { view, query, or_replace } => {
            ddl.replace_return_rule(*view, query.clone(), *or_replace)
        }
        RuleStmt::Rename { table, name, new_name } => ddl.rename_rule(*table, name, new_name),
        RuleStmt::Drop { table, name, if_exists } => ddl.drop_rule(*table, name, *if_exists),
    })?;
    Ok(ExecResult::command(tag))
}
