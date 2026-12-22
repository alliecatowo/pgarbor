//! Extensibility DDL (operators, aggregates, operator classes/families, casts, conversions,
//! collations, extensions; amendment pgarbor-sql-05): one `run_ddl` with `CatalogTxn::run_ext`,
//! then the outcome's follow-ups (CASCADE drops may remove relations), tag = `ExtDdl::tag`.
use pgarbor_catalog::ddl::ext_spec::ExtDdl;
use pgarbor_catalog::ddl::foreign::ForeignDdl;
use pgarbor_catalog::snapshot::ClassRef;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::rewrite::SqlExprRewriter;

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::result::ExecResult;

pub fn exec_ext(cx: &mut ExecContext, stmt: &ExtDdl) -> Result<ExecResult> {
    let tag = stmt.tag();
    cx.txn.check_writable(tag)?;
    if let ExtDdl::Foreign(foreign) = stmt {
        // A user-defined option validator runs before the row is stored.
        let (check, _) = run_ddl(cx, |ddl| ddl.foreign_option_check(foreign))?;
        if let Some(check) = check {
            crate::plfunc::validate_options(cx, &check)?;
        }
    }
    let (_, outcome) = run_ddl(cx, |ddl| match stmt {
        // Moving member objects rewrites stored expression text.
        ExtDdl::AlterExtensionSchema { name, schema } => ddl.alter_extension_schema(name, schema, &SqlExprRewriter),
        other => ddl.run_ext(other),
    })?;
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    if let ExtDdl::Foreign(ForeignDdl::TableOptions { table, .. }) = stmt {
        let env = &cx.se.env;
        if let Some(ClassRef::Relation(oid)) = env.lookup_class(table.schema.as_deref(), &table.name)? {
            validate_foreign_table(cx, oid)?;
        }
    }
    Ok(ExecResult::command(tag))
}

/// Call the user-defined option validator for the options of a foreign table and of its columns. A failure
/// undoes the statement that has just stored them.
pub(crate) fn validate_foreign_table(cx: &mut ExecContext, table: Oid) -> Result<()> {
    for check in pgarbor_catalog::ddl::foreign::foreign_table_checks(&cx.se.env, table)? {
        crate::plfunc::validate_options(cx, &check)?;
    }
    Ok(())
}
