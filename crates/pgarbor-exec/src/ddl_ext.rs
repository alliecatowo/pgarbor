//! Extensibility DDL (operators, aggregates, operator classes/families, casts, conversions,
//! collations, extensions; amendment pgarbor-sql-05): one `run_ddl` with `CatalogTxn::run_ext`,
//! then the outcome's follow-ups (CASCADE drops may remove relations), tag = `ExtDdl::tag`.
use pgarbor_catalog::ddl::ext_spec::ExtDdl;
use pgarbor_catalog::model::ObjClass;
use pgarbor_core::locks::LockMode;
use pgarbor_common::{PgError, Result, Severity};
use pgarbor_sql::rewrite::SqlExprRewriter;

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::result::ExecResult;

pub fn exec_ext(cx: &mut ExecContext, stmt: &ExtDdl) -> Result<ExecResult> {
    let tag = stmt.tag();
    cx.txn.check_writable(tag)?;
    if let ExtDdl::AlterExtensionSchema { name, schema } = stmt {
        let env = cx.se.env.clone();
        let snap = env.snapshot();
        if let Some(ext) = env.extension_oid(name).and_then(|oid| snap.user_extension(oid)) {
            if ext.relocatable && env.lookup_namespace(schema).is_some_and(|target| target != ext.namespace) {
                let mut tables: Vec<_> = ext.members.iter().filter(|m| m.class == ObjClass::Relation)
                    .map(|m| m.oid).collect();
                tables.sort_unstable();
                tables.dedup();
                for oid in tables {
                    crate::rel_locks::lock_relation(cx, oid, LockMode::AccessExclusive)?;
                }
            }
        }
    }
    let (_, outcome) = run_ddl(cx, |ddl| match stmt {
        // Moving member objects rewrites stored expression text.
        ExtDdl::AlterExtensionSchema { name, schema } => ddl.alter_extension_schema(name, schema, &SqlExprRewriter),
        other => ddl.run_ext(other),
    })?;
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    Ok(ExecResult::command(tag))
}
