//! Extensibility DDL (operators, aggregates, operator classes/families, casts, conversions,
//! collations, extensions; amendment pgarbor-sql-05): one `run_ddl` with `CatalogTxn::run_ext`,
//! then the outcome's follow-ups (CASCADE drops may remove relations), tag = `ExtDdl::tag`.
//! CREATE EXTENSION also runs SQL statements ([`create_extension`]).
use pgarbor_catalog::ddl::contrib::ExtensionPlan;
use pgarbor_catalog::ddl::ext_spec::ExtDdl;
use pgarbor_catalog::ddl::foreign::{ForeignChange, ForeignDdl};
use crate::ddl_objects::{reference_lost_wait, Reference};
use pgarbor_catalog::env::CatalogEnv;
use pgarbor_catalog::model::ObjClass;
use pgarbor_catalog::DdlOutcome;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_sql::rewrite::SqlExprRewriter;

use crate::context::ExecContext;
use crate::ddl_driver::run_ddl;
use crate::ddl_followup::run_followups;
use crate::result::ExecResult;
use crate::spi;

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
    // Statistics objects change under SHARE UPDATE EXCLUSIVE on their table.
    let env = cx.se.env.clone();
    let tables: Vec<_> = match stmt {
        ExtDdl::CreateStatistics(spec) => vec![spec.relation],
        ExtDdl::DropStatistics { names, .. } => names
            .iter()
            .filter_map(|name| env.lookup_statistic(name).ok().flatten())
            .filter_map(|oid| env.snapshot().statistic_ext(oid).map(|s| s.relation))
            .collect(),
        _ => Vec::new(),
    };
    for table in tables {
        crate::rel_locks::lock_relation(cx, table, LockMode::ShareUpdateExclusive)?;
    }
    if let ExtDdl::CreateExtension { if_not_exists, name, schema, version, cascade } = stmt {
        create_extension(cx, *if_not_exists, name, schema.as_deref(), version.as_deref(), *cascade)?;
        return Ok(ExecResult::command(tag));
    }
    if let ExtDdl::AlterExtensionUpdate { name, version } = stmt {
        let (plan, _) = run_ddl(cx, |ddl| ddl.plan_extension_update(name, version.as_deref()))?;
        if let Some(plan) = plan {
            run_as_script(cx, &plan)?;
        }
        return Ok(ExecResult::command(tag));
    }
    let before = cx.se.env.clone();
    let mut unvalidated = None;
    let applied = run_ddl(cx, |ddl| match stmt {
        ExtDdl::Foreign(foreign) => {
            unvalidated = ddl.run_foreign(foreign)?;
            Ok(())
        }
        // Moving member objects rewrites stored expression text.
        ExtDdl::AlterExtensionSchema { name, schema } => ddl.alter_extension_schema(name, schema, &SqlExprRewriter),
        ExtDdl::AlterTsConfig { .. } | ExtDdl::AlterTsDictionary { .. } => {
            ddl.alter_ts_following(stmt, &SqlExprRewriter)
        }
        other => ddl.run_ext(other),
    })
    .map_err(|error| match stmt {
        ExtDdl::Foreign(ForeignDdl::CreateServer { wrapper, .. }) => {
            let wrapper = before.snapshot().foreign_wrapper_by_name(wrapper).map(|w| Reference::Wrapper(w.oid));
            reference_lost_wait(cx, wrapper.as_slice(), error)
        }
        _ => error,
    });
    let (_, outcome) = match applied {
        Ok(applied) => applied,
        Err(error) => {
            // An OPTIONS action is validated before the next one is applied, so a validator may reject an
            // earlier one first. An error from before the actions, such as a permission check, stands.
            if let ExtDdl::Foreign(ForeignDdl::TableOptions { table, changes, .. }) = stmt {
                let (checks, failure) = pgarbor_catalog::ddl::foreign::altered_option_checks(&before, table, changes)?;
                if failure.is_some_and(|f| f.sqlstate == error.sqlstate && f.message == error.message) {
                    for check in checks {
                        crate::plfunc::validate_options(cx, &check)?;
                    }
                }
            }
            return Err(error);
        }
    };
    let outcome = match unvalidated {
        Some(change) => store_validated(cx, change)?,
        None => outcome,
    };
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    if matches!(stmt, ExtDdl::CreatePublication { .. }) && cx.se.guc.get("wal_level").as_deref() != Some("logical") {
        let warning = PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "\"wal_level\" is insufficient to publish logical changes",
        )
        .with_hint("Set \"wal_level\" to \"logical\" before creating subscriptions.")
        .with_severity(Severity::Warning);
        cx.notice(warning);
    }
    if let ExtDdl::Foreign(ForeignDdl::TableOptions { table, changes, .. }) = stmt {
        // A failure undoes the statement that has just stored the options.
        for check in pgarbor_catalog::ddl::foreign::altered_option_checks(&before, table, changes)?.0 {
            crate::plfunc::validate_options(cx, &check)?;
        }
    }
    Ok(ExecResult::command(tag))
}

/// The command a subscription statement is named by when it cannot run inside a transaction block
/// or a function: it would have to make or drop a slot at the publisher.
pub fn subscription_outside_block(env: &CatalogEnv, stmt: &ExtDdl) -> Option<&'static str> {
    use pgarbor_catalog::ddl::subscription::{create_outside_block_only, outside_block_only};
    match stmt {
        ExtDdl::CreateSubscription { defs, .. } => create_outside_block_only(defs),
        ExtDdl::AlterSubscription { name, change } => {
            outside_block_only(env.snapshot(), env.database(), name, Some(change))
        }
        ExtDdl::DropSubscription { name, .. } => outside_block_only(env.snapshot(), env.database(), name, None),
        _ => None,
    }
}

/// Call the user-defined validator for the options of a CREATE or ALTER, then store the row with exactly those.
/// The validator may run statements: if one of them wrote the row to alter, the statement fails.
fn store_validated(cx: &mut ExecContext, change: ForeignChange) -> Result<DdlOutcome> {
    let view = cx.txn.open_read_view();
    if let Some(check) = &change.check {
        crate::plfunc::validate_options(cx, check)?;
    }
    if change.replaced_key().is_some_and(|key| view.is_some_and(|view| view.written(&key))) {
        return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "attempted to update invisible tuple"));
    }
    Ok(run_ddl(cx, |ddl| ddl.store_foreign(change))?.1)
}

/// Call the user-defined option validator for the options of a new foreign table and of its columns. A failure
/// undoes the statement that has just stored them.
pub(crate) fn validate_foreign_table(cx: &mut ExecContext, table: Oid) -> Result<()> {
    for check in pgarbor_catalog::ddl::foreign::foreign_table_checks(&cx.se.env, table)? {
        crate::plfunc::validate_options(cx, &check)?;
    }
    Ok(())
}

/// CREATE EXTENSION: install the required extensions `CASCADE` asks for, then this one.
fn create_extension(
    cx: &mut ExecContext,
    if_not_exists: bool,
    name: &str,
    schema: Option<&str>,
    version: Option<&str>,
    cascade: bool,
) -> Result<()> {
    let (plan, _) = run_ddl(cx, |ddl| ddl.plan_extension(if_not_exists, name, schema, version, cascade))?;
    let Some(plan) = plan else { return Ok(()) };
    for dep in &plan.missing {
        cx.notice(PgError::notice(format!("installing required extension \"{dep}\"")));
        // VERSION is the requesting extension's alone; SCHEMA is shared.
        create_extension(cx, false, dep, schema, None, true)?;
    }
    run_as_script(cx, &plan)
}

/// [`run_script`] as the script role, on the script's search path.
fn run_as_script(cx: &mut ExecContext, plan: &ExtensionPlan) -> Result<()> {
    let role = plan.script_role(&cx.se.env)?;
    let path = plan.script_path(&cx.se.env);
    let saved = cx.se.env.clone();
    let quiet_from = cx.se.notices.borrow().len();
    cx.se.env = saved.with_current_user(role, &path)?;
    cx.stmt.tables.borrow_mut().clear();
    let done = run_script(cx, plan);
    cx.se.env = saved.with_snapshot(cx.se.env.snapshot().clone());
    cx.stmt.tables.borrow_mut().clear();
    // PG runs the script with client_min_messages = warning.
    let mut position = 0;
    cx.se.notices.borrow_mut().retain(|n| {
        position += 1;
        position <= quiet_from || matches!(n.severity, Severity::Warning)
    });
    done
}

/// Create or update the extension's objects in the environment [`run_as_script`] set up.
fn run_script(cx: &mut ExecContext, plan: &ExtensionPlan) -> Result<()> {
    if plan.is_update() {
        let (_, outcome) = run_ddl(cx, |ddl| ddl.update_extension(plan))?;
        return run_followups(cx, &outcome.follow_ups, None, &[]);
    }
    let before = cx.se.env.snapshot().clone();
    let (statements, outcome) = run_ddl(cx, |ddl| ddl.install_extension(plan))?;
    run_followups(cx, &outcome.follow_ups, None, &[])?;
    if statements.is_empty() {
        return Ok(());
    }
    for text in statements {
        for raw in spi::parse(text)? {
            let bound = spi::bind(cx, &raw, &[], None)?;
            let plan = spi::plan(cx, &bound.statement, &bound.param_types)?;
            crate::event_trigger::in_extension(|| {
                spi::execute_bound(cx, &bound.statement, plan.as_ref(), &bound.param_types, &[])
            })?;
        }
    }
    run_ddl(cx, |ddl| ddl.adopt_script_objects(plan, &before)).map(|_| ())
}
