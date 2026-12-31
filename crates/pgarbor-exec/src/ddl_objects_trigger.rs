//! Trigger DDL validation and execution helpers for [`super`].
use pgarbor_catalog::model::FuncKind;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::TriggerCommand;

use super::{ddl_command, unsupported_trigger};
use crate::context::ExecContext;
use crate::result::ExecResult;

pub(crate) fn validate_trigger_function(f: &pgarbor_catalog::model::Function) -> Result<()> {
    if f.kind != FuncKind::Function || f.ret != pgarbor_types::oids::TRIGGER
        || !(f.language == crate::plfunc::LANG_PLPGSQL || f.probin.is_some() || crate::contrib_triggers::is_contrib(f)) || f.retset || !f.args.is_empty()
    {
        return Err(PgError::unimplemented("EXE-35", "trigger function variant"));
    }
    Ok(())
}

fn lock_trigger_table(cx: &mut ExecContext, relation: Oid, mode: pgarbor_core::locks::LockMode) -> Result<()> {
    if !cx.txn.lock_relation(relation, mode, pgarbor_core::WaitPolicy::Block)? {
        return Err(crate::error::relation_lock_not_available(&relation.to_string()));
    }
    Ok(())
}

/// Lock the partitions under partitioned table `relation` when its trigger `name` is a row trigger, which has a
/// copy on each of them, or when `statement_too` (PG `renametrig` visits the partitions for every trigger).
fn lock_trigger_clones(cx: &mut ExecContext, relation: Oid, name: &str, statement_too: bool) -> Result<()> {
    let env = cx.se.env.clone();
    let snapshot = env.snapshot();
    let cloned = snapshot.is_partitioned(relation) && snapshot.triggers_of(relation).any(|t| (t.row || statement_too) && t.name == name);
    if cloned {
        crate::rel_locks::lock_descendants(cx, relation, pgarbor_core::locks::LockMode::AccessExclusive)?;
    }
    Ok(())
}

pub(crate) fn exec_trigger(cx: &mut ExecContext, command: &TriggerCommand) -> Result<ExecResult> {
    use pgarbor_catalog::model::DropBehavior;
    use pgarbor_core::locks::LockMode;

    let tag = command.tag();
    match command {
        TriggerCommand::Create(spec) => {
            let t = &spec.trigger;
            lock_trigger_table(cx, t.relation, LockMode::ShareRowExclusive)?;
            // A row trigger of a partitioned table is made on every partition too (PG `CreateTriggerFiringOn`).
            if t.row && cx.se.env.snapshot().is_partitioned(t.relation) {
                crate::rel_locks::lock_descendants(cx, t.relation, LockMode::ShareRowExclusive)?;
            }
            ddl_command(cx, tag, |ddl| {
                if let Some(f) = ddl.env()?.snapshot().function(t.function) {
                    validate_trigger_function(f)?;
                } else if t.function != crate::triggers::SUPPRESS_REDUNDANT_UPDATES_TRIGGER
                    && crate::tsvector_trigger::ConfigSource::of(t.function).is_none()
                {
                    return Err(unsupported_trigger("built-in trigger functions"));
                }
                ddl.create_trigger(spec).map(drop)
            })
        }
        TriggerCommand::Rename { relation, name, new_name } => {
            lock_trigger_table(cx, *relation, LockMode::AccessExclusive)?;
            lock_trigger_clones(cx, *relation, name, true)?;
            ddl_command(cx, tag, |ddl| ddl.rename_trigger(*relation, name, new_name).map(drop))
        }
        TriggerCommand::Drop { relation, name, if_exists, cascade } => {
            lock_trigger_table(cx, *relation, LockMode::AccessExclusive)?;
            lock_trigger_clones(cx, *relation, name, false)?;
            let behavior = if *cascade { DropBehavior::Cascade } else { DropBehavior::Restrict };
            ddl_command(cx, tag, |ddl| ddl.drop_trigger(*relation, name, *if_exists, behavior))
        }
    }
}
